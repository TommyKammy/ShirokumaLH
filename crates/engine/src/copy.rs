//! A COPY lease carries identity and ETag. Only the transient preparation request
//! contains signed GET URLs. Never propagate request errors or input values.
use super::*;
use datafusion::arrow::array::{Array, BooleanArray};
use datafusion::arrow::compute::{cast, filter};
use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::de::{Deserializer as _, MapAccess, Visitor};
use serde_json::value::RawValue;
use shirokuma_contracts::command::{CopyFile, CopyResult};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, Write};

#[derive(Deserialize)]
pub struct CopyRead {
    options: BTreeMap<String, String>,
    columns: Vec<String>,
    match_by: String,
    on_error: String,
    sources: Vec<Source>,
}
#[derive(Deserialize)]
struct Source {
    file: CopyFile,
    url: String,
}

fn changed() -> EngineError {
    EngineError::new(
        ErrorCode::CatalogVersionChanged,
        "COPY input or destination changed.",
    )
}
fn bad() -> EngineError {
    EngineError::new(ErrorCode::InvalidValueForType, "Invalid COPY input record.")
}
fn unsupported() -> EngineError {
    EngineError::unsupported("Unsupported COPY format option.")
}
fn storage() -> EngineError {
    EngineError::internal("Cannot read the staged file.")
}
async fn download(client: &reqwest::Client, source: &Source) -> Result<File> {
    let mut r = client
        .get(&source.url)
        .header("If-Match", &source.file.etag)
        .send()
        .await
        .map_err(|_| storage())?;
    if r.status() != 200
        || r.headers().get("etag").and_then(|v| v.to_str().ok()) != Some(&source.file.etag)
    {
        return Err(changed());
    }
    let mut file = tempfile::tempfile().map_err(|_| storage())?;
    let mut n = 0;
    while let Some(chunk) = r.chunk().await.map_err(|_| storage())? {
        n += chunk.len() as u64;
        if n > source.file.size {
            return Err(changed());
        }
        file.write_all(&chunk).map_err(|_| storage())?;
    }
    if n != source.file.size {
        return Err(changed());
    }
    file.rewind().map_err(|_| storage())?;
    Ok(file)
}

type Row = Vec<Option<String>>;

fn json_object(raw: &str) -> Option<(HashMap<String, &RawValue>, bool)> {
    struct ObjectVisitor;
    impl<'de> Visitor<'de> for ObjectVisitor {
        type Value = (HashMap<String, &'de RawValue>, bool);

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut values = HashMap::new();
            let mut duplicate = false;
            while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                if values.insert(key, value).is_some() {
                    duplicate = true;
                }
            }
            Ok((values, duplicate))
        }
    }

    let mut de = serde_json::Deserializer::from_str(raw);
    let out = de.deserialize_map(ObjectVisitor).ok()?;
    de.end().ok()?;
    Some(out)
}

struct Decoder<'a> {
    read: &'a CopyRead,
    schema: SchemaRef,
    limits: &'a [(usize, u32)],
    variants: &'a [(String, String)],
    rows: Vec<Row>,
    batches: Vec<RecordBatch>,
    parsed: u64,
    errors: u64,
}

impl CopyRead {
    fn opt<'a>(&'a self, k: &str, default: &'a str) -> &'a str {
        self.options.get(k).map(String::as_str).unwrap_or(default)
    }
    fn yes(&self, k: &str) -> bool {
        self.opt(k, "FALSE") == "TRUE"
    }
    fn key(&self, s: &str) -> String {
        if self.match_by == "CASE_INSENSITIVE" {
            s.to_ascii_uppercase()
        } else {
            s.into()
        }
    }
    fn validate(&self, schema: &SchemaRef, variants: &[(String, String)]) -> Result<()> {
        let ty = self.opt("TYPE", "");
        if ty == "CSV" && self.match_by != "NONE" && !self.yes("PARSE_HEADER") {
            return Err(EngineError::syntax(
                "CSV name matching requires PARSE_HEADER=TRUE.",
            ));
        }
        if ty == "JSON" && self.match_by == "NONE" {
            let single = schema.fields().len() == 1
                && variants.iter().any(|(name, kind)| {
                    name == schema.field(0).name() && crate::variant::is_variant_type(kind)
                });
            if !single {
                return Err(unsupported());
            }
        }
        // Reject options that this reader cannot honor, even if the general
        // FILE FORMAT DDL can store them for a different consumer.
        if (ty != "CSV" && (self.options.contains_key("NULL_IF") || self.yes("TRIM_SPACE")))
            || (ty == "PARQUET" && self.opt("COMPRESSION", "AUTO") != "AUTO")
            || self.opt("SKIP_BLANK_LINES", "TRUE") == "FALSE"
        {
            return Err(unsupported());
        }
        for key in self.options.keys() {
            if !matches!(
                key.as_str(),
                "TYPE"
                    | "COMPRESSION"
                    | "SKIP_HEADER"
                    | "FIELD_DELIMITER"
                    | "PARSE_HEADER"
                    | "FIELD_OPTIONALLY_ENCLOSED_BY"
                    | "TRIM_SPACE"
                    | "NULL_IF"
                    | "EMPTY_FIELD_AS_NULL"
                    | "ERROR_ON_COLUMN_COUNT_MISMATCH"
                    | "STRIP_OUTER_ARRAY"
                    | "SKIP_BYTE_ORDER_MARK"
                    | "SKIP_BLANK_LINES"
            ) {
                return Err(unsupported());
            }
        }
        for (i, n) in self.columns.iter().enumerate() {
            if schema.index_of(n).is_err() || self.columns[..i].contains(n) {
                return Err(EngineError::syntax("Invalid COPY target columns."));
            }
        }
        Ok(())
    }
}
impl Decoder<'_> {
    fn variant_kind(&self, name: &str) -> Option<&str> {
        self.variants
            .iter()
            .find(|(column, _)| column == name)
            .map(|(_, kind)| kind.as_str())
    }
    fn single_variant(&self) -> Option<&str> {
        if self.read.match_by != "NONE" || self.schema.fields().len() != 1 {
            return None;
        }
        self.variant_kind(self.schema.field(0).name())
    }
    fn reject(&mut self, count: u64) -> Result<()> {
        self.errors += count;
        if count > 0 && self.read.on_error == "ABORT_STATEMENT" {
            return Err(bad());
        }
        Ok(())
    }
    fn row(&mut self, row: Option<Row>) -> Result<()> {
        self.parsed += 1;
        if let Some(row) = row {
            self.rows.push(row);
            if self.rows.len() >= 8192 {
                self.flush()?
            }
            Ok(())
        } else {
            self.reject(1)
        }
    }
    fn flush(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let inputs = (0..self.schema.fields().len())
            .map(|i| {
                Arc::new(StringArray::from_iter(
                    self.rows.iter().map(|r| r[i].as_deref()),
                )) as ArrayRef
            })
            .collect();
        self.append_batch(inputs, self.rows.len())?;
        self.rows.clear();
        Ok(())
    }

    // CSV and JSON supply text, Parquet supplies native Arrow arrays in target order.
    fn append_batch(&mut self, inputs: Vec<ArrayRef>, rows: usize) -> Result<()> {
        let mut valid = vec![true; rows];
        let mut arrays = Vec::new();
        for (i, (field, input)) in self.schema.fields().iter().zip(inputs).enumerate() {
            let mut col = cast(input.as_ref(), field.data_type()).map_err(|_| bad())?;
            if let Some(kind) = self.variant_kind(field.name()) {
                let text = cast(col.as_ref(), &DataType::Utf8).map_err(|_| bad())?;
                let strings = text
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(bad)?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(rows);
                for (j, ok) in valid.iter_mut().enumerate() {
                    if !*ok || strings.is_null(j) {
                        out.push(None);
                        continue;
                    }
                    match crate::variant::canonicalize(kind, strings.value(j)) {
                        Ok(value) => out.push(Some(value)),
                        Err(_) => {
                            *ok = false;
                            out.push(None);
                        }
                    }
                }
                col = Arc::new(StringArray::from(out));
            }
            let limit = self
                .limits
                .iter()
                .find(|(p, _)| *p == i)
                .map(|(_, n)| *n as usize);
            for (j, ok) in valid.iter_mut().enumerate() {
                if col.is_null(j) && (!field.is_nullable() || !input.is_null(j)) {
                    *ok = false;
                }
            }
            if let Some(limit) = limit {
                let text = cast(col.as_ref(), &DataType::Utf8).map_err(|_| bad())?;
                let strings = text
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(bad)?;
                for (ok, value) in valid.iter_mut().zip(strings.iter()) {
                    if value.is_some_and(|s| s.chars().count() > limit) {
                        *ok = false;
                    }
                }
            }
            arrays.push(col);
        }
        let errors = valid.iter().filter(|v| !**v).count();
        self.reject(errors as u64)?;
        if errors > 0 {
            let mask = BooleanArray::from(valid);
            for a in &mut arrays {
                *a = filter(a.as_ref(), &mask)?;
            }
        }
        dml::check_required_fields(&self.schema, &arrays)?;
        self.batches
            .push(RecordBatch::try_new(self.schema.clone(), arrays)?);
        Ok(())
    }
    fn positions(&self, names: &[String]) -> Result<Vec<Option<usize>>> {
        let named = self.read.match_by != "NONE";
        let columns = if named { names } else { &self.read.columns };
        if columns.is_empty() {
            return Ok((0..self.schema.fields().len()).map(Some).collect());
        }
        let keys: Vec<_> = columns.iter().map(|s| self.read.key(s)).collect();
        if keys.iter().enumerate().any(|(i, k)| keys[..i].contains(k)) {
            return Err(bad());
        }
        let positions: Vec<_> = self
            .schema
            .fields()
            .iter()
            .map(|f| {
                let key = self.read.key(f.name());
                keys.iter().position(|k| k == &key)
            })
            .collect();
        if positions.iter().all(Option::is_none) {
            return Err(bad());
        }
        Ok(positions)
    }
    fn csv(&mut self, mut reader: impl Read) -> Result<()> {
        let config = self.read;
        let options =
            crate::csv::CsvOptions::from_options(&config.options, true).ok_or_else(unsupported)?;
        let mut data = Vec::new();
        reader.read_to_end(&mut data).map_err(|_| storage())?;
        let records = crate::csv::parse_records(&data, &options);
        let mut iter = records.into_iter().skip(options.skip_header);
        let names: Vec<String> = if options.parse_header {
            match iter.next() {
                Some(Ok(record)) => record.into_iter().map(|f| f.text).collect(),
                Some(Err(())) | None => {
                    if iter.len() == 0 {
                        vec![]
                    } else {
                        return Err(bad());
                    }
                }
            }
        } else {
            vec![]
        };
        let positions = self.positions(&names)?;
        let width = if !names.is_empty() {
            names.len()
        } else if config.columns.is_empty() {
            positions.len()
        } else {
            config.columns.len()
        };
        for record in iter {
            let record = match record {
                Ok(record) => record,
                Err(()) => {
                    self.row(None)?;
                    continue;
                }
            };
            if record.len() != width
                && config.opt("ERROR_ON_COLUMN_COUNT_MISMATCH", "TRUE") == "TRUE"
            {
                self.row(None)?;
                continue;
            }
            let values = positions
                .iter()
                .map(|pos| {
                    let field = record.get((*pos)?)?;
                    let text = if options.trim_space {
                        field.text.trim()
                    } else {
                        field.text.as_str()
                    };
                    let null = !field.quoted
                        && ((text.is_empty() && options.empty_as_null)
                            || options.nulls.iter().any(|v| v == text));
                    if null { None } else { Some(text.to_owned()) }
                })
                .collect();
            self.row(Some(values))?;
        }
        Ok(())
    }
    fn json_row(&mut self, raw: &RawValue) -> Result<()> {
        // Keep numeric tokens verbatim until the destination type is known.
        // Parsing through Value::Number would round decimals via f64.
        let Some((obj, duplicate)) = json_object(raw.get()) else {
            return self.row(None);
        };
        if duplicate && !self.variants.is_empty() {
            return self.row(None);
        }
        let mut values = HashMap::new();
        for (k, v) in obj {
            if values.insert(self.read.key(&k), v.get()).is_some() {
                return self.row(None);
            }
        }
        let mut row = Vec::new();
        let mut matched = false;
        for field in self.schema.fields() {
            let value = values.get(&self.read.key(field.name()));
            matched |= value.is_some();
            if self.variant_kind(field.name()).is_some() {
                row.push(value.map(|v| (*v).to_owned()));
            } else {
                row.push(match value.copied() {
                    None | Some("null") => None,
                    Some(v) if v.starts_with('"') => {
                        Some(serde_json::from_str(v).map_err(|_| bad())?)
                    }
                    Some(v) if v.starts_with(['[', '{']) => return self.row(None),
                    Some(v) => Some(v.to_owned()),
                });
            }
        }
        self.row(matched.then_some(row))
    }
    fn json_record(&mut self, raw: &RawValue) -> Result<()> {
        if self.single_variant().is_some() {
            self.row(Some(vec![Some(raw.get().to_owned())]))
        } else {
            self.json_row(raw)
        }
    }
    fn json(&mut self, reader: impl BufRead) -> Result<()> {
        if self.read.yes("STRIP_OUTER_ARRAY") {
            let array: Vec<Box<RawValue>> = serde_json::from_reader(reader).map_err(|_| bad())?;
            for v in array {
                self.json_record(&v)?
            }
        } else {
            // Split before decoding: invalid UTF-8 belongs to a single record.
            // I/O and decompression failures still abort the read.
            for line in reader.split(b'\n') {
                let line = line.map_err(|_| storage())?;
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                match serde_json::from_slice(&line) {
                    Ok(v) => self.json_record(v)?,
                    Err(_) => self.row(None)?,
                }
            }
        }
        Ok(())
    }
    fn parquet(&mut self, file: File) -> Result<()> {
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|_| bad())?;
        let names: Vec<_> = builder
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        let positions = self.positions(&names)?;
        if self.read.match_by == "NONE"
            && names.len()
                != if self.read.columns.is_empty() {
                    self.schema.fields().len()
                } else {
                    self.read.columns.len()
                }
        {
            return Err(bad());
        }
        for batch in builder.build().map_err(|_| bad())? {
            let batch = batch.map_err(|_| bad())?;
            let inputs = positions
                .iter()
                .zip(self.schema.fields())
                .map(|(pos, field)| match pos {
                    Some(i) => batch.column(*i).clone(),
                    None => new_null_array(field.data_type(), batch.num_rows()),
                })
                .collect();
            self.append_batch(inputs, batch.num_rows())?;
            self.parsed += batch.num_rows() as u64;
        }
        Ok(())
    }
    fn decode(&mut self, mut file: File) -> Result<()> {
        let ty = self.read.opt("TYPE", "CSV");
        if ty == "PARQUET" {
            self.parquet(file)?
        } else {
            let mut magic = [0; 2];
            let gzip = file.read(&mut magic).map_err(|_| storage())? == 2 && magic == [31, 139];
            file.rewind().map_err(|_| storage())?;
            let input: Box<dyn Read> = match self.read.opt("COMPRESSION", "AUTO") {
                "AUTO" if !gzip => Box::new(file),
                "GZIP" | "AUTO" => Box::new(flate2::read::MultiGzDecoder::new(file)),
                "NONE" => Box::new(file),
                _ => return Err(unsupported()),
            };
            let mut reader = BufReader::new(input);
            if self.read.opt("SKIP_BYTE_ORDER_MARK", "TRUE") == "TRUE"
                && reader
                    .fill_buf()
                    .map_err(|_| bad())?
                    .starts_with(&[239, 187, 191])
            {
                reader.consume(3);
            }
            match ty {
                "CSV" => self.csv(reader)?,
                "JSON" => self.json(reader)?,
                _ => return Err(unsupported()),
            }
        }
        self.flush()
    }
}

type CopyPrepared = (Option<CommitBody>, String, Option<String>);

impl Engine {
    pub async fn prepare_copy(
        &self,
        scope: &StatementScope,
        evidence: Evidence,
        version: &PinnedVersion,
        prefixes: &[String],
        read: CopyRead,
    ) -> Result<(Option<CommitBody>, String)> {
        let (body, report, _) = self
            .prepare_copy_with_access(scope, evidence, version, prefixes, read)
            .await?;
        Ok((body, report))
    }

    /// COPY INTO の準備と、更新先の列を記録したアクセス情報を返す。
    pub fn prepare_copy_with_access<'a>(
        &'a self,
        scope: &'a StatementScope,
        evidence: Evidence,
        version: &'a PinnedVersion,
        prefixes: &'a [String],
        read: CopyRead,
    ) -> BoxFuture<'a, Result<CopyPrepared>> {
        Box::pin(async move {
            let (result, access) = crate::access::scope(async {
                let _ticket = crate::runtime::admit().await;
                crate::cancel::admitted();

                let [b] = scope.bindings.as_slice() else {
                    return Err(changed());
                };
                let pinned = self.pin(b).await?;
                if pinned.version() != *version
                    || crate::snapshot::write_prefixes(pinned.table(), &evidence) != prefixes
                {
                    return Err(changed());
                }
                let resolved = self
                    .resolve_table(b, Arc::new(pinned.clone()), &VersionReport::default())
                    .await?;
                let target = WriteTarget {
                    pinned,
                    policies: resolved.policies,
                    string_limits: b.string_limits.clone(),
                    timestamp_zones: b.timestamp_zones.clone(),
                    variants: b.variant_columns.clone(),
                    name: b.name.clone(),
                    table: b.table.clone(),
                    namespace: b.namespace.clone(),
                    wap_branch: None,
                };
                check_current(&target)?;
                let schema = Arc::new(schema_to_arrow_schema(target.pinned.iceberg_schema())?);
                let modified: Vec<String> = if read.columns.is_empty() {
                    target
                        .pinned
                        .iceberg_schema()
                        .as_struct()
                        .fields()
                        .iter()
                        .map(|f| f.name.clone())
                        .collect()
                } else {
                    read.columns.clone()
                };
                let limits = target.bounded_strings()?;
                read.validate(&schema, &target.variants)?;
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|_| storage())?;
                let table = target.pinned.table();
                let identity = crate::row_identity::field_id(table.metadata())?;
                let mut results = vec![];
                let mut added_data = vec![];
                for source in &read.sources {
                    let file = download(&client, source).await?;
                    let mut d = Decoder {
                        read: &read,
                        schema: schema.clone(),
                        limits: &limits,
                        variants: &target.variants,
                        parsed: 0,
                        errors: 0,
                        rows: vec![],
                        batches: vec![],
                    };
                    if let Err(e) = d.decode(file) {
                        if e.code != ErrorCode::InvalidValueForType
                            || read.on_error == "ABORT_STATEMENT"
                        {
                            return Err(e);
                        }
                        d.batches.clear();
                        d.parsed += 1;
                        d.errors += 1;
                    }
                    // Row policies are statement constraints and are never handled by ON_ERROR.
                    dml::check_row_access(
                        &scope.security,
                        &target.policies,
                        &target.timestamp_zones,
                        &schema,
                        d.batches.clone(),
                    )
                    .await?;
                    if d.errors > 0 && read.on_error == "SKIP_FILE" {
                        d.batches.clear();
                    }
                    let loaded = d.batches.iter().map(|b| b.num_rows() as u64).sum();
                    let status = if d.errors == 0 {
                        "LOADED"
                    } else if loaded > 0 {
                        "PARTIALLY_LOADED"
                    } else {
                        "LOAD_FAILED"
                    };
                    results.push(CopyResult {
                        file: source.file.clone(),
                        parsed: d.parsed,
                        loaded,
                        errors: d.errors,
                        status: status.into(),
                    });
                    if loaded > 0 {
                        if let Some(id) = identity {
                            d.batches = crate::row_identity::assign(
                                table.metadata().current_schema(),
                                id,
                                d.batches,
                            )?;
                        }
                        added_data
                            .extend(dml::write_data_files(table, d.batches, &evidence).await?);
                    }
                }
                let report = serde_json::to_string(&results)?;
                if added_data.is_empty() {
                    crate::access::record_modified(&target.name, modified);
                    return Ok((None, report));
                }
                let mut built = build_commit(
                    table,
                    SnapshotChange {
                        added_data,
                        ..Default::default()
                    },
                    &evidence,
                    "copy",
                )
                .await?;
                built.body.updates[0]["snapshot"]["summary"]["shirokuma.copy.files"] =
                    json!(report);
                crate::access::record_modified(&target.name, modified);
                Ok((Some(built.body), report))
            })
            .await;
            let (body, report) = result?;
            Ok((body, report, access))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::parquet::arrow::ArrowWriter;

    #[test]
    fn variant_json_copy_preserves_raw_values_null_and_rejects_duplicates() {
        let schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "PAYLOAD",
            DataType::Utf8,
            true,
        )]));
        let variants = vec![("PAYLOAD".to_string(), "VARIANT".to_string())];
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "JSON".into())]),
            columns: vec![],
            match_by: "NONE".into(),
            on_error: "CONTINUE".into(),
            sources: vec![],
        };
        read.validate(&schema, &variants).unwrap();
        let mut d = Decoder {
            read: &read,
            schema: schema.clone(),
            limits: &[],
            variants: &variants,
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        let input = b"{\"n\":9007199254740993,\"d\":12345678901234567890.12345678901234567890}\n{\"a\":1,\"a\":2}\nnull\n[1,2]\n";
        d.json(&input[..]).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (4, 1));
        let batch = &d.batches[0];
        assert_eq!(batch.num_rows(), 3);
        let values = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(
            values.value(0),
            r#"{"n":9007199254740993,"d":12345678901234567890.12345678901234567890}"#
        );
        assert_eq!(values.value(1), "null");
        assert_eq!(values.value(2), "[1,2]");

        // OBJECT and ARRAY reject top-level JSON null and mismatched shapes per row.
        let obj = vec![("PAYLOAD".to_string(), "OBJECT".to_string())];
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "JSON".into())]),
            columns: vec![],
            match_by: "NONE".into(),
            on_error: "CONTINUE".into(),
            sources: vec![],
        };
        let mut d = Decoder {
            read: &read,
            schema,
            limits: &[],
            variants: &obj,
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        let input = b"null\n[]\n{\"ok\":1}\n";
        d.json(&input[..]).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (3, 2));
        assert_eq!(d.batches[0].num_rows(), 1);
    }

    #[test]
    fn variant_json_copy_by_column_name_distinguishes_missing_and_null() {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, true),
            Field::new("PAYLOAD", DataType::Utf8, true),
        ]));
        let variants = vec![("PAYLOAD".to_string(), "VARIANT".to_string())];
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "JSON".into())]),
            columns: vec![],
            match_by: "CASE_SENSITIVE".into(),
            on_error: "ABORT_STATEMENT".into(),
            sources: vec![],
        };
        let mut d = Decoder {
            read: &read,
            schema,
            limits: &[],
            variants: &variants,
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        let input = b"{\"ID\":1,\"PAYLOAD\":null}\n{\"ID\":2}\n{\"ID\":3,\"PAYLOAD\":{\"x\":1}}\n";
        d.json(&input[..]).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (3, 0));
        let batch = &d.batches[0];
        assert_eq!(batch.num_rows(), 3);
        let values = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(values.value(0), "null");
        assert!(values.is_null(1));
        assert_eq!(values.value(2), r#"{"x":1}"#);
    }

    #[test]
    fn variant_json_copy_rejects_top_level_duplicate_keys_only_for_variant_tables() {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, true),
            Field::new("PAYLOAD", DataType::Utf8, true),
        ]));
        let variants = vec![("PAYLOAD".to_string(), "VARIANT".to_string())];
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "JSON".into())]),
            columns: vec![],
            match_by: "CASE_SENSITIVE".into(),
            on_error: "CONTINUE".into(),
            sources: vec![],
        };
        let mut d = Decoder {
            read: &read,
            schema: schema.clone(),
            limits: &[],
            variants: &variants,
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        let input = b"{\"ID\":1,\"PAYLOAD\":{\"a\":1}}\n\
                      {\"ID\":2,\"ID\":3,\"PAYLOAD\":{\"b\":2}}\n\
                      {\"ID\":4,\"PAYLOAD\":{\"c\":1},\"PAYLOAD\":{\"d\":2}}\n\
                      {\"ID\":5,\"PAYLOAD\":{\"a\":1,\"a\":2}}\n\
                      {\"ID\":6,\"PAYLOAD\":{\"ok\":6}}\n";
        d.json(&input[..]).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (5, 3));
        let batch = &d.batches[0];
        assert_eq!(batch.num_rows(), 2);
        let ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!((ids.value(0), ids.value(1)), (1, 6));
        let payloads = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(payloads.value(0), r#"{"a":1}"#);
        assert_eq!(payloads.value(1), r#"{"ok":6}"#);

        // Tables without semi-structured columns keep the existing overwrite behavior.
        let mut plain = Decoder {
            read: &read,
            schema: Arc::new(ArrowSchema::new(vec![Field::new(
                "ID",
                DataType::Int64,
                true,
            )])),
            limits: &[],
            variants: &[],
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        plain.json(&b"{\"ID\":7,\"ID\":8}\n"[..]).unwrap();
        plain.flush().unwrap();
        assert_eq!((plain.parsed, plain.errors), (1, 0));
        let ids = plain.batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(ids.value(0), 8);
    }

    #[test]
    fn ndjson_preserves_decimal_tokens_on_both_sides_of_invalid_utf8() {
        use datafusion::arrow::array::Decimal128Array;
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "JSON".into())]),
            columns: vec![],
            match_by: "CASE_INSENSITIVE".into(),
            on_error: "CONTINUE".into(),
            sources: vec![],
        };
        let mut d = Decoder {
            read: &read,
            schema: Arc::new(ArrowSchema::new(vec![Field::new(
                "N",
                DataType::Decimal128(38, 2),
                false,
            )])),
            limits: &[],
            variants: &[],
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        let input = b"{\"n\":9007199254740991.11}\r\n\xff\n\n{\"N\":-1234567890123456.78}";
        d.json(&input[..]).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (3, 1));
        let values = d.batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(
            values.values().as_ref(),
            &[900719925474099111, -123456789012345678]
        );
    }

    #[test]
    fn parquet_binary_is_not_decoded_as_utf8_and_bad_rows_are_filtered() {
        use datafusion::arrow::array::BinaryArray;
        let bytes: &[u8] = &[0xff, 0, 0x80];
        let binary = BinaryArray::from(vec![Some(bytes), None, Some(bytes), Some(bytes)]);
        let ids = StringArray::from(vec!["1", "2", "invalid", "4"]);
        let names = StringArray::from(vec!["one", "two", "ok", "long"]);
        let source = RecordBatch::try_from_iter(vec![
            ("bytes", Arc::new(binary) as ArrayRef),
            ("id", Arc::new(ids) as ArrayRef),
            ("name", Arc::new(names) as ArrayRef),
        ])
        .unwrap();
        let mut file = tempfile::tempfile().unwrap();
        let mut writer = ArrowWriter::try_new(&mut file, source.schema(), None).unwrap();
        writer.write(&source).unwrap();
        writer.close().unwrap();
        file.rewind().unwrap();
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "PARQUET".into())]),
            columns: vec![],
            match_by: "CASE_INSENSITIVE".into(),
            on_error: "CONTINUE".into(),
            sources: vec![],
        };
        let mut d = Decoder {
            read: &read,
            schema: Arc::new(ArrowSchema::new(vec![
                Field::new("ID", DataType::Int64, false),
                Field::new("BYTES", DataType::Binary, true),
                Field::new("NAME", DataType::Utf8, false),
                Field::new("MISSING", DataType::Int64, true),
            ])),
            limits: &[(2, 3)],
            variants: &[],
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        d.decode(file).unwrap();
        assert_eq!((d.parsed, d.errors), (4, 2));
        let batch = &d.batches[0];
        assert_eq!(batch.num_rows(), 2);
        let data = batch
            .column(1)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .unwrap();
        assert!(data.is_valid(0));
        assert_eq!(data.value(0), bytes);
        assert!(data.is_null(1));
        assert_eq!(batch.column(3).null_count(), 2);
    }

    #[test]
    fn parquet_by_name_preserves_null_and_large_integer() {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("LABEL", DataType::Utf8, true),
        ]));
        let source = RecordBatch::try_from_iter(vec![
            (
                "label",
                Arc::new(StringArray::from(vec![Some("ok"), None])) as ArrayRef,
            ),
            (
                "id",
                Arc::new(Int64Array::from(vec![9007199254740993, 2])) as ArrayRef,
            ),
        ])
        .unwrap();
        let mut file = tempfile::tempfile().unwrap();
        let mut writer = ArrowWriter::try_new(&mut file, source.schema(), None).unwrap();
        writer.write(&source).unwrap();
        writer.close().unwrap();
        file.rewind().unwrap();
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "PARQUET".into())]),
            columns: vec![],
            match_by: "CASE_INSENSITIVE".into(),
            on_error: "ABORT_STATEMENT".into(),
            sources: vec![],
        };
        read.validate(&schema, &[]).unwrap();
        let mut d = Decoder {
            read: &read,
            schema,
            limits: &[],
            variants: &[],
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        };
        d.decode(file).unwrap();
        assert_eq!((d.parsed, d.errors), (2, 0));
        let batch = &d.batches[0];
        let id = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(id.value(0), 9007199254740993);
        assert!(batch.column(1).is_null(1));
    }
}
