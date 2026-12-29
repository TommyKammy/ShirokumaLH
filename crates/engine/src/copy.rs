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
fn csv_parse_error(error: crate::csv::ParseError<EngineError>) -> EngineError {
    match error {
        crate::csv::ParseError::Limit(_) => storage(),
        crate::csv::ParseError::Callback(error) => error,
    }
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
    vectors: &'a [crate::vector_storage::VectorColumn],
    rows: Vec<Row>,
    batches: Vec<RecordBatch>,
    parsed: u64,
    errors: u64,
}

struct CsvStream<'a> {
    read: &'a CopyRead,
    options: &'a crate::csv::CsvOptions,
    skipped: usize,
    resolved: bool,
    header_error: bool,
    positions: Vec<Option<usize>>,
    width: usize,
}

impl<'a> CsvStream<'a> {
    fn new(read: &'a CopyRead, options: &'a crate::csv::CsvOptions) -> Self {
        Self {
            read,
            options,
            skipped: options.skip_header,
            resolved: false,
            header_error: false,
            positions: Vec::new(),
            width: 0,
        }
    }

    fn resolve(&mut self, decoder: &mut Decoder<'_>, names: &[String]) -> Result<()> {
        if self.resolved {
            return Ok(());
        }
        let positions = decoder.positions(names)?;
        let width = if !names.is_empty() {
            names.len()
        } else if self.read.columns.is_empty() {
            positions.len()
        } else {
            self.read.columns.len()
        };
        self.positions = positions;
        self.width = width;
        self.resolved = true;
        Ok(())
    }

    fn record(
        &mut self,
        decoder: &mut Decoder<'_>,
        record: std::result::Result<Vec<crate::csv::Field>, ()>,
    ) -> Result<()> {
        if self.skipped > 0 {
            self.skipped -= 1;
            return Ok(());
        }
        if self.options.parse_header && !self.resolved {
            if self.header_error {
                return Err(bad());
            }
            match record {
                Ok(fields) => {
                    let names: Vec<String> = fields.into_iter().map(|field| field.text).collect();
                    self.resolve(decoder, &names)?;
                    return Ok(());
                }
                Err(()) => {
                    self.header_error = true;
                    return Ok(());
                }
            }
        }
        decoder.csv_row(record, self)
    }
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
            let mut col = if self
                .vectors
                .iter()
                .any(|vector| vector.name == field.name().as_str())
            {
                // CSV/JSON supply text. An omitted nullable VECTOR column (or an
                // all-null column) is an all-null StringArray; turn only that
                // into a typed NULL. Non-null text is still rejected by the
                // normal VECTOR validation path.
                let vector_input =
                    if input.data_type() == &DataType::Utf8 && input.null_count() == input.len() {
                        new_null_array(&DataType::Null, input.len())
                    } else {
                        Arc::clone(&input)
                    };
                crate::vector_storage::coerce_vector_array(&vector_input, field)?
            } else if crate::formats::stored_tz(field.data_type())
                && matches!(input.data_type(), DataType::Timestamp(..))
            {
                crate::formats::native_pairs(&input, field.data_type()).map_err(|_| bad())?
            } else if crate::formats::stored_tz(field.data_type())
                && input.data_type() == &DataType::Utf8
            {
                use datafusion::arrow::array::{
                    Int32Array, StructArray, TimestampMicrosecondArray,
                };
                let DataType::Struct(fields) = field.data_type() else {
                    return Err(bad());
                };
                // Null children on malformed text feed the usual ON_ERROR row checks below.
                let (times, offsets): (Vec<_>, Vec<_>) = input
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(bad)?
                    .iter()
                    .map(|text| {
                        text.and_then(|s| {
                            let us =
                                crate::formats::parse_timestamp(s, "AUTO", "UTC", false).ok()?;
                            let offset = chrono::DateTime::parse_from_rfc3339(s)
                                .or_else(|_| {
                                    chrono::DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f %z")
                                })
                                .map_or(0, |dt| dt.offset().local_minus_utc() / 60);
                            Some((Some(us), Some(offset)))
                        })
                        .unwrap_or_default()
                    })
                    .unzip();
                let utc = TimestampMicrosecondArray::from(times)
                    .with_data_type(fields[0].data_type().clone());
                let valid = utc.nulls().cloned();
                Arc::new(
                    StructArray::try_new(
                        fields.clone(),
                        vec![Arc::new(utc), Arc::new(Int32Array::from(offsets))],
                        valid,
                    )
                    .map_err(|_| bad())?,
                ) as ArrayRef
            } else {
                cast(input.as_ref(), field.data_type()).map_err(|_| bad())?
            };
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
    fn csv_row(
        &mut self,
        record: std::result::Result<Vec<crate::csv::Field>, ()>,
        stream: &CsvStream<'_>,
    ) -> Result<()> {
        let record = match record {
            Ok(record) => record,
            Err(()) => return self.row(None),
        };
        if record.len() != stream.width
            && self.read.opt("ERROR_ON_COLUMN_COUNT_MISMATCH", "TRUE") == "TRUE"
        {
            return self.row(None);
        }
        let values = stream
            .positions
            .iter()
            .map(|pos| {
                let field = record.get((*pos)?)?;
                let text = if stream.options.trim_space {
                    field.text.trim()
                } else {
                    field.text.as_str()
                };
                let null = !field.quoted
                    && ((text.is_empty() && stream.options.empty_as_null)
                        || stream.options.nulls.iter().any(|v| v == text));
                if null { None } else { Some(text.to_owned()) }
            })
            .collect();
        self.row(Some(values))
    }
    fn csv(&mut self, mut reader: impl Read) -> Result<()> {
        let config = self.read;
        let options =
            crate::csv::CsvOptions::from_options(&config.options, true).ok_or_else(unsupported)?;
        let mut stream = CsvStream::new(config, &options);
        if !options.parse_header {
            stream.resolve(self, &[])?;
        }
        let mut parser = crate::csv::CsvParser::new(&options, None);
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => parser
                    .feed(&buf[..n], &mut |record| stream.record(self, record))
                    .map_err(csv_parse_error)?,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(storage()),
            }
        }
        parser
            .finish(&mut |record| stream.record(self, record))
            .map_err(csv_parse_error)?;
        if options.parse_header && !stream.resolved {
            stream.resolve(self, &[])?;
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
                    .map_err(|_| storage())?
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
                let vectors = target.pinned.vectors().to_vec();
                check_current(&target)?;
                let schema = crate::vector_storage::arrow_schema_with_vectors(
                    target.pinned.iceberg_schema(),
                    target.pinned.vectors(),
                )?;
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
                        vectors: &vectors,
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
            vectors: &[],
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
            vectors: &[],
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
            vectors: &[],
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
            vectors: &[],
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
            vectors: &[],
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
            vectors: &[],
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
        use datafusion::arrow::array::{Int32Array, StructArray, TimestampMicrosecondArray};
        let stamps = TimestampMicrosecondArray::from(vec![Some(-1), None, Some(0), Some(1)])
            .with_timezone("UTC");
        let tz = DataType::Struct(
            vec![
                Field::new("__lh_utc_us", stamps.data_type().clone(), true),
                Field::new("__lh_offset_minutes", DataType::Int32, true),
            ]
            .into(),
        );
        let names = StringArray::from(vec!["one", "two", "ok", "long"]);
        let source = RecordBatch::try_from_iter(vec![
            ("stamp", Arc::new(stamps) as ArrayRef),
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
                Field::new("STAMP", tz, true),
            ])),
            limits: &[(2, 3)],
            variants: &[],
            vectors: &[],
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
        let pair = batch
            .column(4)
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();
        assert!(pair.is_null(1));
        assert_eq!(
            pair.column(0)
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .unwrap()
                .value(0),
            -1
        );
        assert_eq!(
            pair.column(1)
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap()
                .value(0),
            0
        );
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
            vectors: &[],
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

    struct ShortReader {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
        reads: usize,
        tail_error: bool,
    }

    impl ShortReader {
        fn new(data: impl Into<Vec<u8>>, chunk: usize) -> Self {
            Self {
                data: data.into(),
                pos: 0,
                chunk: chunk.max(1),
                reads: 0,
                tail_error: false,
            }
        }

        fn with_tail_error(mut self) -> Self {
            self.tail_error = true;
            self
        }
    }

    impl Read for ShortReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            if self.pos >= self.data.len() {
                if self.tail_error {
                    return Err(std::io::Error::other("trailing read error"));
                }
                return Ok(0);
            }
            let n = (self.data.len() - self.pos).min(buf.len()).min(self.chunk);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn utf8_schema(names: &[&str]) -> SchemaRef {
        Arc::new(ArrowSchema::new(
            names
                .iter()
                .map(|name| Field::new(*name, DataType::Utf8, true))
                .collect::<Vec<_>>(),
        ))
    }

    fn csv_read(options: &[(&str, &str)], on_error: &str, match_by: &str) -> CopyRead {
        CopyRead {
            options: options
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect(),
            columns: vec![],
            match_by: match_by.to_string(),
            on_error: on_error.to_string(),
            sources: vec![],
        }
    }

    fn decoder<'a>(
        read: &'a CopyRead,
        schema: SchemaRef,
        vectors: &'a [crate::vector_storage::VectorColumn],
    ) -> Decoder<'a> {
        Decoder {
            read,
            schema,
            limits: &[],
            variants: &[],
            vectors,
            parsed: 0,
            errors: 0,
            rows: vec![],
            batches: vec![],
        }
    }

    fn csv_decoder<'a>(read: &'a CopyRead, schema: SchemaRef) -> Decoder<'a> {
        decoder(read, schema, &[])
    }

    fn string_values(batch: &RecordBatch, column: usize) -> &StringArray {
        batch
            .column(column)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
    }

    #[test]
    fn csv_copy_streams_records_across_short_and_boundary_reads() {
        let read = csv_read(
            &[("TYPE", "CSV"), ("SKIP_HEADER", "1")],
            "ABORT_STATEMENT",
            "NONE",
        );
        let input = b"id,note,extra\r\n1,\"\",\"a\"\"b\"\r\n2,,\"line1\r\nline2\"\r\n3,\"caf\xc3\xa9\",\"x\"y\r\n";
        for chunk in [1, 2, 3, 4, 5, 7, 16, input.len()] {
            let mut d = csv_decoder(&read, utf8_schema(&["ID", "NOTE", "EXTRA"]));
            d.csv(ShortReader::new(input.to_vec(), chunk)).unwrap();
            d.flush().unwrap();
            assert_eq!((d.parsed, d.errors), (3, 0), "chunk size {chunk}");
            let batch = &d.batches[0];
            assert_eq!(batch.num_rows(), 3);
            let ids = string_values(batch, 0);
            let notes = string_values(batch, 1);
            let extras = string_values(batch, 2);
            assert_eq!(ids.value(0), "1");
            assert_eq!(ids.value(1), "2");
            assert_eq!(ids.value(2), "3");
            assert!(!notes.is_null(0));
            assert_eq!(notes.value(0), "");
            assert!(notes.is_null(1));
            assert_eq!(notes.value(2), "café");
            assert_eq!(extras.value(0), "a\"b");
            assert_eq!(extras.value(1), "line1\r\nline2");
            assert_eq!(extras.value(2), "xy");
        }
    }

    #[test]
    fn csv_copy_streaming_honors_skip_header_and_parse_header() {
        let read = csv_read(
            &[
                ("TYPE", "CSV"),
                ("SKIP_HEADER", "1"),
                ("PARSE_HEADER", "TRUE"),
            ],
            "ABORT_STATEMENT",
            "CASE_INSENSITIVE",
        );
        let schema = utf8_schema(&["A", "B"]);
        let input = b"\xff,bad\r\nb,a\r\nvalb,vala\r\n\"\",\r\n";
        for chunk in [1, 3, input.len()] {
            let mut d = csv_decoder(&read, schema.clone());
            d.csv(ShortReader::new(input.to_vec(), chunk)).unwrap();
            d.flush().unwrap();
            assert_eq!((d.parsed, d.errors), (2, 0), "chunk size {chunk}");
            let batch = &d.batches[0];
            assert_eq!(batch.num_rows(), 2);
            let a = string_values(batch, 0);
            let b = string_values(batch, 1);
            assert_eq!(a.value(0), "vala");
            assert!(a.is_null(1));
            assert_eq!(b.value(0), "valb");
            assert!(!b.is_null(1));
            assert_eq!(b.value(1), "");
        }
    }

    #[test]
    fn csv_copy_continue_processes_records_after_invalid_utf8() {
        let read = csv_read(&[("TYPE", "CSV")], "CONTINUE", "NONE");
        let mut d = csv_decoder(&read, utf8_schema(&["A"]));
        d.csv(ShortReader::new(b"ok\n\xff\nnext\n".to_vec(), 2))
            .unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (3, 1));
        let batch = &d.batches[0];
        assert_eq!(batch.num_rows(), 2);
        let a = string_values(batch, 0);
        assert_eq!(a.value(0), "ok");
        assert_eq!(a.value(1), "next");
    }

    #[test]
    fn csv_copy_flushes_before_trailing_read_error() {
        let read = csv_read(&[("TYPE", "CSV")], "ABORT_STATEMENT", "NONE");
        let mut input = Vec::with_capacity(8192 * 2);
        for _ in 0..8192 {
            input.extend_from_slice(b"1\n");
        }
        let mut d = csv_decoder(&read, utf8_schema(&["A"]));
        let mut reader = ShortReader::new(input, 1024).with_tail_error();
        let err = d.csv(&mut reader).unwrap_err();
        assert_eq!(err.code, ErrorCode::InternalError);
        assert_eq!((d.parsed, d.errors), (8192, 0));
        assert!(d.rows.is_empty());
        assert_eq!(d.batches.len(), 1);
        assert_eq!(d.batches[0].num_rows(), 8192);
        assert!(reader.reads > 1);
    }

    #[test]
    fn csv_copy_abort_stops_before_trailing_read_error_and_input() {
        let read = csv_read(&[("TYPE", "CSV")], "ABORT_STATEMENT", "NONE");
        let mut d = csv_decoder(&read, utf8_schema(&["A"]));
        let mut reader = ShortReader::new(b"\xff\n1\n2\n".to_vec(), 4).with_tail_error();
        let err = d.csv(&mut reader).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValueForType);
        assert_eq!(reader.reads, 1);
        assert_eq!((d.parsed, d.errors), (1, 1));
        assert!(d.rows.is_empty());
    }

    #[test]
    fn csv_copy_io_error_is_storage_even_when_skipping() {
        for (skip, input, parsed) in [
            ("0", b"a,b\nc,d\n".to_vec(), 2),
            ("1", b"skip,me\nc,d\n".to_vec(), 1),
            ("0", b"a,b\nc,part".to_vec(), 1),
        ] {
            let read = csv_read(
                &[("TYPE", "CSV"), ("SKIP_HEADER", skip)],
                "SKIP_FILE",
                "NONE",
            );
            let mut d = csv_decoder(&read, utf8_schema(&["A", "B"]));
            let mut reader = ShortReader::new(input, 4).with_tail_error();
            let err = d.csv(&mut reader).unwrap_err();
            assert_eq!(err.code, ErrorCode::InternalError, "skip={skip}");
            assert_eq!((d.parsed, d.errors), (parsed, 0), "skip={skip}");
            assert_eq!(d.rows.len(), parsed as usize, "skip={skip}");
        }
    }

    #[test]
    fn csv_copy_corrupt_gzip_is_storage_even_when_skipping() {
        let read = csv_read(&[("TYPE", "CSV")], "SKIP_FILE", "NONE");
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&[31, 139, 0]).unwrap();
        file.rewind().unwrap();
        let mut d = csv_decoder(&read, utf8_schema(&["A"]));
        let err = d.decode(file).unwrap_err();
        assert_eq!(err.code, ErrorCode::InternalError);
    }

    #[test]
    fn csv_copy_decode_reads_plain_and_gzip_csv() {
        let read = csv_read(
            &[("TYPE", "CSV"), ("SKIP_HEADER", "1")],
            "ABORT_STATEMENT",
            "NONE",
        );
        let schema = utf8_schema(&["A", "B"]);
        let input = b"\xef\xbb\xbfid,val\r\n1,\"x\"\"y\"\r\n2,\"line\r\nbreak\"\r\n";
        for plain in [true, false] {
            let bytes = if plain {
                input.to_vec()
            } else {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(input).unwrap();
                encoder.finish().unwrap()
            };
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&bytes).unwrap();
            file.rewind().unwrap();
            let mut d = csv_decoder(&read, schema.clone());
            d.decode(file).unwrap();
            assert_eq!((d.parsed, d.errors), (2, 0), "plain={plain}");
            let batch = &d.batches[0];
            assert_eq!(batch.num_rows(), 2);
            let a = string_values(batch, 0);
            let b = string_values(batch, 1);
            assert_eq!((a.value(0), a.value(1)), ("1", "2"));
            assert_eq!(b.value(0), "x\"y");
            assert_eq!(b.value(1), "line\r\nbreak");
        }

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(b"id,val\r\n1,\"x\"\"y\"\r\n2,\"line\r\nbreak\"\r\n")
            .unwrap();
        let compressed = encoder.finish().unwrap();
        let mut d = csv_decoder(&read, schema);
        let decoder = flate2::read::MultiGzDecoder::new(ShortReader::new(compressed, 1));
        d.csv(decoder).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (2, 0));
        let batch = &d.batches[0];
        assert_eq!(string_values(batch, 0).value(1), "2");
        assert_eq!(string_values(batch, 1).value(1), "line\r\nbreak");
    }

    fn vector_copy_fixture() -> (SchemaRef, Vec<crate::vector_storage::VectorColumn>) {
        let vector = Field::new(
            "V",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 3),
            true,
        );
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, true),
            vector,
        ]));
        let vectors = vec![crate::vector_storage::VectorColumn::new(
            "V".to_string(),
            3,
            2,
            3,
        )];
        (schema, vectors)
    }

    #[test]
    fn copy_csv_and_json_turn_omitted_or_all_null_vector_columns_into_typed_nulls() {
        use datafusion::arrow::array::FixedSizeListArray;
        let (schema, vectors) = vector_copy_fixture();
        let read = |kind: &str, columns: &[&str], match_by: &str| CopyRead {
            options: BTreeMap::from([("TYPE".into(), kind.into())]),
            columns: columns.iter().map(|name| (*name).to_string()).collect(),
            match_by: match_by.into(),
            on_error: "ABORT_STATEMENT".into(),
            sources: vec![],
        };
        let check = |batch: &RecordBatch, expected_ids: &[i64]| {
            let ids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            assert_eq!(ids.values(), expected_ids);
            let column = batch.column(1);
            assert!(matches!(
                column.data_type(),
                DataType::FixedSizeList(child, 3) if child.data_type() == &DataType::Float32
            ));
            assert_eq!(column.null_count(), expected_ids.len());
            let list = column
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .unwrap();
            for i in 0..expected_ids.len() {
                assert!(list.is_null(i));
            }
        };

        let csv = read("CSV", &["ID"], "NONE");
        let mut d = decoder(&csv, schema.clone(), &vectors);
        d.csv(ShortReader::new(b"1\n2\n".to_vec(), 1)).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (2, 0));
        check(&d.batches[0], &[1, 2]);

        let csv = read("CSV", &[], "NONE");
        let mut d = decoder(&csv, schema.clone(), &vectors);
        d.csv(ShortReader::new(b"3,\n4,\\N\n".to_vec(), 2)).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (2, 0));
        check(&d.batches[0], &[3, 4]);

        let json = read("JSON", &[], "CASE_SENSITIVE");
        let mut d = decoder(&json, schema, &vectors);
        d.json(&b"{\"ID\":5}\n{\"ID\":6,\"V\":null}\n"[..]).unwrap();
        d.flush().unwrap();
        assert_eq!((d.parsed, d.errors), (2, 0));
        check(&d.batches[0], &[5, 6]);
    }

    #[test]
    fn copy_still_rejects_non_null_vector_text_and_invalid_vector_inputs() {
        use datafusion::arrow::array::{FixedSizeListArray, Float32Array, Float64Array};
        let (schema, vectors) = vector_copy_fixture();
        let csv = csv_read(&[("TYPE", "CSV")], "ABORT_STATEMENT", "NONE");
        let mut d = decoder(&csv, schema.clone(), &vectors);
        d.csv(ShortReader::new(b"1,\"[1,0,0]\"\n".to_vec(), 1))
            .unwrap();
        assert_eq!(d.flush().unwrap_err().code, ErrorCode::InvalidValueForType);

        let json = csv_read(&[("TYPE", "JSON")], "ABORT_STATEMENT", "CASE_SENSITIVE");
        let mut d = decoder(&json, schema.clone(), &vectors);
        d.json(&b"{\"ID\":1,\"V\":\"[1,0,0]\"}\n"[..]).unwrap();
        assert_eq!(d.flush().unwrap_err().code, ErrorCode::InvalidValueForType);

        let wrong_dimension = Arc::new(
            FixedSizeListArray::try_new(
                Arc::new(Field::new("item", DataType::Float32, false)),
                2,
                Arc::new(Float32Array::from(vec![1.0, 2.0])),
                None,
            )
            .unwrap(),
        ) as ArrayRef;
        let wrong_type = Arc::new(
            FixedSizeListArray::try_new(
                Arc::new(Field::new("item", DataType::Float64, true)),
                3,
                Arc::new(Float64Array::from(vec![1.0, 2.0, 3.0])),
                None,
            )
            .unwrap(),
        ) as ArrayRef;
        for (input, code) in [
            (wrong_dimension, ErrorCode::VectorDimensionMismatch),
            (wrong_type, ErrorCode::InvalidValueForType),
        ] {
            let mut d = decoder(&csv, schema.clone(), &vectors);
            let err = d
                .append_batch(vec![Arc::new(Int64Array::from(vec![1])), input], 1)
                .unwrap_err();
            assert_eq!(err.code, code);
        }

        let non_nullable = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, true),
            Field::new(
                "V",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 3),
                false,
            ),
        ]));
        let read = CopyRead {
            options: BTreeMap::from([("TYPE".into(), "CSV".into())]),
            columns: vec!["ID".into()],
            match_by: "NONE".into(),
            on_error: "ABORT_STATEMENT".into(),
            sources: vec![],
        };
        let mut d = decoder(&read, non_nullable, &vectors);
        d.csv(ShortReader::new(b"1\n".to_vec(), 1)).unwrap();
        assert_eq!(d.flush().unwrap_err().code, ErrorCode::InvalidValueForType);
    }
}
