//! Frozen query inputs and output columns for a new, unpublished table.
use super::*;
use datafusion::arrow::array::AsArray;
use datafusion::arrow::datatypes::{
    DataType, Time64MicrosecondType, Time64NanosecondType, TimeUnit, TimestampNanosecondType,
    UInt64Type,
};
use futures::future::BoxFuture;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CtasPlan {
    pub sql: String,
    pub scope: StatementScope,
    pub columns: Vec<ColumnSpec>,
}

type Versions = BTreeMap<(String, String, Option<i32>, Option<i64>), PinnedVersion>;

impl Engine {
    fn freeze_table<'a>(
        &'a self,
        table: &'a mut Binding,
        versions: &'a mut Versions,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let key = (
                table.namespace.clone(),
                table.table.clone(),
                table.schema_id,
                table.snapshot_id,
            );
            if !versions.contains_key(&key) {
                let pin = self.pin(table).await?.version();
                versions.insert(key.clone(), pin);
            }
            table.frozen = versions.get(&key).cloned();
            if let Some(policies) = &mut table.policies {
                for mapping in &mut policies.mapping {
                    self.freeze_table(mapping, versions).await?;
                }
            }
            Ok(())
        })
    }

    fn freeze_view<'a>(
        &'a self,
        view: &'a mut ViewBinding,
        versions: &'a mut Versions,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if view.metadata.is_some() {
                return Err(EngineError::unsupported("System views are read-only"));
            }
            for binding in view.bindings.iter_mut().chain(&mut view.row_access_mapping) {
                self.freeze_table(binding, versions).await?;
            }
            for nested in &mut view.views {
                self.freeze_view(nested, versions).await?;
            }
            Ok(())
        })
    }

    /// Pin the destination and every read together, including self reads through views.
    pub async fn plan_frozen_dml(
        &self,
        sql: String,
        mut scope: StatementScope,
        version: &PinnedVersion,
    ) -> Result<CtasPlan> {
        let target = write_target(&parse_one(&sql)?)?;
        let mut versions = Versions::new();
        for b in &mut scope.bindings {
            self.freeze_table(b, &mut versions).await?;
        }
        for stream in &mut scope.streams {
            self.freeze_table(&mut stream.source, &mut versions).await?;
            stream.end_fixed = true;
            stream.end_snapshot = stream.source.frozen.as_ref().and_then(|v| v.snapshot_id);
        }
        for v in &mut scope.views {
            self.freeze_view(v, &mut versions).await?;
        }
        let first = scope
            .bindings
            .first()
            .ok_or_else(|| EngineError::syntax("Missing DML target"))?;
        if target.as_deref() != Some(first.name.as_str()) || first.frozen.as_ref() != Some(version)
        {
            return Err(EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "DML target changed during inspection.",
            ));
        }
        Ok(CtasPlan {
            sql,
            scope,
            columns: Vec::new(),
        })
    }

    pub async fn plan_ctas(&self, sql: String, mut scope: StatementScope) -> Result<CtasPlan> {
        let _ticket = crate::runtime::admit().await;
        crate::cancel::admitted();
        if !scope.streams.is_empty() {
            return Err(EngineError::unsupported(
                "Streams cannot be read by CTAS yet.",
            ));
        }
        let mut parsed = parse_bound(&sql, &scope.security)?;
        crate::vector::rewrite_statement(&mut parsed)?;
        let types = crate::variant::TypeCatalog::from_scope_with_streams(
            &scope.bindings,
            &scope.views,
            &scope.streams,
        );
        crate::variant::rewrite_statement(&mut parsed, &types)?;
        let DFStatement::Statement(stmt) = parsed else {
            return Err(EngineError::syntax("Expected SELECT"));
        };
        let Statement::Query(mut query) = *stmt else {
            return Err(EngineError::syntax("Expected SELECT"));
        };
        let inferred = crate::variant::query_columns(&mut query, &types)?;
        let mut versions = Versions::new();
        let report = VersionReport::default();
        let mut tables = Vec::new();
        for b in &mut scope.bindings {
            self.freeze_table(b, &mut versions).await?;
            tables.push(
                self.resolve_table(b, Arc::new(self.pin(b).await?), &report)
                    .await?,
            );
        }
        let mut views = Vec::new();
        for v in &mut scope.views {
            self.freeze_view(v, &mut versions).await?;
            views.push(self.resolve_view(v, v.name.clone(), &report).await?);
        }
        let ctx = Resolved {
            tables,
            streams: Vec::new(),
            views,
            security: scope.security.clone(),
        }
        .session()
        .await?;
        crate::functions::offset_results(&mut query)?;
        let physical = ctx
            .sql(&query.to_string())
            .await?
            .create_physical_plan()
            .await?;
        let physical_fields = physical
            .schema()
            .fields()
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let logical_hints: Vec<Option<String>> = if inferred.len() == physical_fields.len() {
            inferred
                .iter()
                .map(|c| {
                    if c.logical_type == "TIMESTAMP_LTZ" {
                        Some(c.logical_type.clone())
                    } else {
                        crate::variant::variant_kind_of(&c.logical_type).map(str::to_string)
                    }
                })
                .collect()
        } else {
            vec![None; physical_fields.len()]
        };
        let columns = physical_fields
            .iter()
            .zip(logical_hints)
            .map(|(f, variant)| {
                Ok(ColumnSpec {
                    name: f.name().clone(),
                    logical_type: ctas_logical_type(f, variant.as_deref())?,
                    nullable: f.is_nullable(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(CtasPlan {
            sql,
            scope,
            columns,
        })
    }
}

impl Engine {
    /// Build a data snapshot even for zero rows. A CREATE marker alone never proves CTAS completion.
    pub async fn prepare_ctas_data(
        &self,
        plan: &CtasPlan,
        namespace: &str,
        name: &str,
        uuid: &str,
        prefixes: &[String],
        evidence: Evidence,
    ) -> Result<CommitBody> {
        self.prepare_ctas_data_with_access(plan, namespace, name, uuid, prefixes, None, evidence)
            .await
            .map(|(body, _)| body)
    }

    /// Build CTAS data and return the source access profile as well. `target_name` is the
    /// observed fully qualified destination name; the new table's output columns are recorded
    /// as modified only after the source query produced the expected schema.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_ctas_data_with_access<'a>(
        &'a self,
        plan: &'a CtasPlan,
        namespace: &'a str,
        name: &'a str,
        uuid: &'a str,
        prefixes: &'a [String],
        target_name: Option<&'a str>,
        evidence: Evidence,
    ) -> BoxFuture<'a, Result<(CommitBody, Option<String>)>> {
        Box::pin(async move {
            let table = self.load(namespace, name).await?;
            let metadata = table.metadata();
            let create = Evidence {
                operation: evidence.operation,
                child: 0,
            };
            if evidence.child != 1
                || metadata.uuid().to_string() != uuid
                || metadata.current_snapshot_id().is_some()
                || metadata.current_schema_id() != 0
                || !metadata.properties().contains_key(&create.key())
                || crate::snapshot::write_prefixes(&table, &evidence) != prefixes
            {
                return Err(EngineError::new(
                    ErrorCode::CatalogVersionChanged,
                    "The CTAS destination or lease changed.",
                ));
            }
            let identity = crate::row_identity::field_id(metadata)?
                .ok_or_else(|| EngineError::internal("Missing CTAS row identity"))?;
            let schema =
                crate::row_identity::logical_schema(metadata, metadata.current_schema().clone())?;
            let declared: Vec<(String, String)> = schema
                .as_struct()
                .fields()
                .iter()
                .enumerate()
                .filter_map(|(i, field)| {
                    plan.columns
                        .get(i)
                        .map(|column| (field.name.clone(), column.logical_type.clone()))
                })
                .collect();
            let vectors = crate::vector_storage::vectors_from_schema_and_types(&schema, &declared)?;
            let target = crate::vector_storage::arrow_schema_with_vectors(&schema, &vectors)?;
            let modified: Vec<String> = target
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect();
            let (result, access) = crate::access::scope(async {
                let result = self.execute_scoped(&plan.sql, &plan.scope, None).await?;
                if result.schema.fields().len() != target.fields().len()
                    || !result
                        .schema
                        .fields()
                        .iter()
                        .zip(target.fields())
                        .all(|(a, b)| a.name() == b.name())
                {
                    return Err(EngineError::new(
                        ErrorCode::CatalogVersionChanged,
                        "The CTAS output schema changed.",
                    ));
                }
                if let Some(target_name) = target_name {
                    crate::access::record_modified(target_name, modified);
                }
                Ok(result)
            })
            .await;
            let result = result?;
            let conversion = target
                .fields()
                .iter()
                .any(|f| crate::formats::stored_tz(f.data_type()))
                .then(|| base_session(&plan.scope.security));
            let mut batches = Vec::new();
            for batch in result.batches {
                let mut cols: Vec<ArrayRef> = Vec::with_capacity(target.fields().len());
                for (i, (column, field)) in batch.columns().iter().zip(target.fields()).enumerate()
                {
                    let mut col = if vectors.iter().any(|v| v.name == field.name().as_str()) {
                        crate::vector_storage::coerce_vector_array(column, field)?
                    } else {
                        if let Some(ctx) = &conversion
                            && crate::formats::stored_tz(field.data_type())
                        {
                            validate_tz_source(column)?;
                            crate::formats::store_tz(ctx, column, field.data_type())?
                        } else {
                            cast_ctas_column(column, field.data_type())?
                        }
                    };
                    if let Some(kind) = plan
                        .columns
                        .get(i)
                        .and_then(|c| crate::variant::variant_kind_of(&c.logical_type))
                    {
                        col = crate::variant::canonicalize_array(kind, &col)?;
                    }
                    cols.push(col);
                }
                batches.push(RecordBatch::try_new(target.clone(), cols)?);
            }
            dml::check_not_null(&batches)?;
            let physical =
                crate::row_identity::assign(metadata.current_schema(), identity, batches)?;
            let added_data = dml::write_data_files(&table, physical, &evidence).await?;
            let body = build_commit(
                &table,
                SnapshotChange {
                    added_data,
                    ..Default::default()
                },
                &evidence,
                "ctas",
            )
            .await?
            .body;
            Ok((body, access))
        })
    }
}

fn validate_tz_source(column: &ArrayRef) -> Result<()> {
    match column.data_type() {
        ty if crate::formats::stored_tz(ty) || ty == &crate::formats::offset_type() => Ok(()),
        DataType::Timestamp(unit, Some(zone)) if zone.starts_with(['+', '-']) => {
            if *unit == TimeUnit::Nanosecond
                && column
                    .as_primitive::<TimestampNanosecondType>()
                    .iter()
                    .flatten()
                    .any(|n| n % 1000 != 0)
            {
                return Err(EngineError::new(
                    ErrorCode::NumericValueOutOfRange,
                    "CTAS TIMESTAMP_TZ would lose sub-microsecond precision",
                ));
            }
            Ok(())
        }
        _ => Err(EngineError::unsupported(
            "CTAS expected an explicit timestamp offset",
        )),
    }
}

// Iceberg TIME and TIMESTAMP use microseconds. Arrow's strict casts still
// truncate nanoseconds, so check the remainder before converting any batch.
fn cast_ctas_column(column: &ArrayRef, target: &DataType) -> Result<ArrayRef> {
    use DataType::*;
    use TimeUnit::*;
    let invalid = match (column.data_type(), target) {
        (Date64, Date32) => column
            .as_primitive::<datafusion::arrow::datatypes::Date64Type>()
            .iter()
            .flatten()
            .any(|ms| ms % 86_400_000 != 0 || i32::try_from(ms / 86_400_000).is_err()),
        (UInt64, Int64) => column
            .as_primitive::<UInt64Type>()
            .iter()
            .flatten()
            .any(|v| v > i64::MAX as u64),
        (Time64(Nanosecond), Time64(Microsecond)) => column
            .as_primitive::<Time64NanosecondType>()
            .iter()
            .flatten()
            .any(|v| v % 1000 != 0),
        (Timestamp(Nanosecond, None), Timestamp(Microsecond, None)) => column
            .as_primitive::<TimestampNanosecondType>()
            .iter()
            .flatten()
            .any(|v| v % 1000 != 0),
        // Zoned-to-zoned Arrow casts preserve the instant, not the wall clock.
        (Timestamp(Microsecond, Some(_)), Timestamp(Microsecond, Some(_))) => false,
        (Time32(_) | Time64(_), Time64(Microsecond))
        | (Timestamp(_, None), Timestamp(Microsecond, None)) => false,
        (_, Time64(_) | Timestamp(_, _)) => {
            return Err(EngineError::unsupported(
                "The CTAS temporal type differs from its planned type.",
            ));
        }
        _ => false,
    };
    if invalid {
        return Err(EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            format!(
                "CTAS cannot represent {} as {target} without loss",
                column.data_type()
            ),
        ));
    }
    let converted = cast_with_options(
        column,
        target,
        &CastOptions {
            safe: false,
            ..Default::default()
        },
    )?;
    if target == &Time64(Microsecond)
        && converted
            .as_primitive::<Time64MicrosecondType>()
            .iter()
            .flatten()
            .any(|us| !(0..86_400_000_000).contains(&us))
    {
        return Err(EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "CTAS TIME outside one day",
        ));
    }
    Ok(converted)
}

fn ctas_logical_type(f: &Field, variant: Option<&str>) -> Result<String> {
    use DataType::*;
    if let Some(kind) = variant {
        // A zone alone cannot distinguish LTZ from offset-preserving TZ.
        if kind == "TIMESTAMP_LTZ"
            && !matches!(f.data_type(), Timestamp(TimeUnit::Microsecond, Some(_)))
        {
            return Err(EngineError::unsupported("LTZ requires zoned microseconds"));
        }
        return Ok(kind.to_string());
    }
    Ok(match f.data_type() {
        Int8 | Int16 | Int32 | Int64 | UInt64 => "BIGINT".into(),
        Float32 | Float64 => "DOUBLE".into(),
        Decimal128(p, s) if *s >= 0 && (*s as u8) <= *p && *p <= 38 => {
            format!("NUMBER({p},{s})")
        }
        Utf8 | LargeUtf8 | Utf8View => "VARCHAR".into(),
        Binary | LargeBinary | BinaryView => "BINARY".into(),
        Boolean => "BOOLEAN".into(),
        Date32 | Date64 => "DATE".into(),
        Time32(_) | Time64(_) => "TIME".into(),
        Timestamp(_, None) => "TIMESTAMP_NTZ".into(),
        Timestamp(_, Some(zone)) if zone.starts_with(['+', '-']) => "TIMESTAMP_TZ".into(),
        ty if crate::formats::stored_tz(ty) || ty == &crate::formats::offset_type() => {
            "TIMESTAMP_TZ".into()
        }
        FixedSizeList(child, size) if child.data_type() == &DataType::Float32 => {
            let dimension = u32::try_from(*size).map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidParameterValue,
                    "VECTOR dimension must be between 1 and 4096.",
                )
            })?;
            let vector = shirokuma_core::vector::VectorType::new(dimension)
                .map_err(|err| EngineError::new(err.code, err.message))?;
            format!("VECTOR(FLOAT,{})", vector.dimension())
        }
        other => {
            return Err(EngineError::unsupported(format!(
                "Unsupported CTAS output type {other}."
            )));
        }
    })
}

impl CtasPlan {
    /// Accept only the authorized scope with a physical version added to every dependency.
    pub fn matches_dml_scope(&self, expected: &StatementScope) -> bool {
        fn clear_table(b: &mut Binding) -> bool {
            b.frozen.take().is_some()
                && b.policies
                    .as_mut()
                    .is_none_or(|p| p.mapping.iter_mut().all(clear_table))
        }
        fn clear_view(v: &mut ViewBinding) -> bool {
            v.bindings
                .iter_mut()
                .chain(&mut v.row_access_mapping)
                .all(clear_table)
                && v.views.iter_mut().all(clear_view)
        }
        let mut scope = self.scope.clone();
        scope.bindings.iter_mut().all(clear_table)
            && scope.streams.iter_mut().all(|s| {
                s.end_fixed = false;
                s.end_snapshot = None;
                clear_table(&mut s.source)
            })
            && scope.views.iter_mut().all(clear_view)
            && serde_json::to_value(scope)
                .is_ok_and(|s| serde_json::to_value(expected).is_ok_and(|e| s == e))
    }

    /// Revalidate tables whose data participated in row/masking policy decisions
    /// before making materialized rows visible. Ordinary inputs stay snapshot-isolated.
    pub async fn mapping_access_current(&self, engine: &Engine) -> Result<bool> {
        fn table_mappings<'a>(b: &'a Binding, mapping: bool, out: &mut Vec<&'a Binding>) {
            if mapping {
                out.push(b);
            }
            if let Some(p) = &b.policies {
                for m in &p.mapping {
                    table_mappings(m, true, out);
                }
            }
        }
        fn view_mappings<'a>(v: &'a ViewBinding, out: &mut Vec<&'a Binding>) {
            for b in &v.bindings {
                table_mappings(b, false, out);
            }
            for b in &v.row_access_mapping {
                table_mappings(b, true, out);
            }
            for nested in &v.views {
                view_mappings(nested, out);
            }
        }
        let mut mappings = Vec::new();
        for b in &self.scope.bindings {
            table_mappings(b, false, &mut mappings);
        }
        for stream in &self.scope.streams {
            table_mappings(&stream.source, false, &mut mappings);
        }
        for v in &self.scope.views {
            view_mappings(v, &mut mappings);
        }
        for binding in mappings {
            let current = engine
                .current_version(&binding.namespace, &binding.table)
                .await?;
            if binding.frozen.as_ref() != Some(&current) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctas_datetime_types_have_explicit_behavior() {
        let field = |ty| Field::new("X", ty, true);
        assert_eq!(
            ctas_logical_type(&field(DataType::Date32), None).unwrap(),
            "DATE"
        );
        assert_eq!(
            ctas_logical_type(&field(DataType::Date64), None).unwrap(),
            "DATE"
        );
        use TimeUnit::*;
        for (ty, name) in [
            (DataType::Timestamp(Microsecond, None), "TIMESTAMP_NTZ"),
            (DataType::Time64(Microsecond), "TIME"),
            (DataType::Time32(Second), "TIME"),
            (DataType::UInt64, "BIGINT"),
        ] {
            assert_eq!(ctas_logical_type(&field(ty), None).unwrap(), name);
        }
        let zoned = field(DataType::Timestamp(Microsecond, Some("UTC".into())));
        assert_eq!(
            ctas_logical_type(&zoned, Some("TIMESTAMP_LTZ")).unwrap(),
            "TIMESTAMP_LTZ"
        );
        for ty in [
            DataType::Timestamp(Microsecond, None),
            DataType::Timestamp(Nanosecond, Some("UTC".into())),
        ] {
            assert!(ctas_logical_type(&field(ty), Some("TIMESTAMP_LTZ")).is_err());
        }
        assert_eq!(
            ctas_logical_type(&zoned, None).unwrap_err().code,
            ErrorCode::FeatureNotSupported
        );
        assert_eq!(
            ctas_logical_type(&field(DataType::Utf8), Some("VARIANT")).unwrap(),
            "VARIANT"
        );
    }
    #[test]
    fn ctas_tz_and_date_boundaries() {
        use datafusion::arrow::array::{Date64Array, TimestampNanosecondArray};
        for (zone, v, valid) in [
            ("+05:30", -1000, true),
            ("-03:30", -1001, false),
            ("UTC", 1000, false),
        ] {
            let col: ArrayRef =
                Arc::new(TimestampNanosecondArray::from(vec![None, Some(v)]).with_timezone(zone));
            assert_eq!(validate_tz_source(&col).is_ok(), valid);
        }
        for (ms, valid) in [
            (-86400000, true),
            (1, false),
            (-1, false),
            (i64::from(i32::MAX) * 86400000 + 86400000, false),
        ] {
            let col: ArrayRef = Arc::new(Date64Array::from(vec![None, Some(ms)]));
            assert_eq!(cast_ctas_column(&col, &DataType::Date32).is_ok(), valid);
        }
    }
    #[test]
    fn ctas_checked_boundaries() {
        use TimeUnit::Microsecond;
        use datafusion::arrow::array::{
            Time64NanosecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt64Array,
        };
        let ts = DataType::Timestamp(Microsecond, None);
        let time = DataType::Time64(Microsecond);
        let values: ArrayRef = Arc::new(UInt64Array::from(vec![Some(i64::MAX as u64), None]));
        let result = cast_ctas_column(&values, &DataType::Int64).unwrap();
        assert_eq!(
            result.as_ref(),
            &Int64Array::from(vec![Some(i64::MAX), None])
        );
        let cases: Vec<(ArrayRef, DataType)> = vec![
            (
                Arc::new(UInt64Array::from(vec![1, i64::MAX as u64 + 1])),
                DataType::Int64,
            ),
            (
                Arc::new(TimestampNanosecondArray::from(vec![-1001])),
                ts.clone(),
            ),
            (Arc::new(TimestampSecondArray::from(vec![i64::MAX])), ts),
            (Arc::new(Time64NanosecondArray::from(vec![1])), time.clone()),
            (
                Arc::new(Time64NanosecondArray::from(vec![-1000])),
                time.clone(),
            ),
            (
                Arc::new(Time64NanosecondArray::from(vec![86_400_000_000_000])),
                time,
            ),
        ];
        for (input, target) in cases {
            let error = cast_ctas_column(&input, &target).unwrap_err();
            assert_eq!(
                error.code,
                ErrorCode::NumericValueOutOfRange,
                "{input:?}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn ctas_query_types_and_storage_values() {
        use TimeUnit::Microsecond;
        use datafusion::arrow::array::{Time64MicrosecondArray, TimestampMicrosecondArray};
        let ctx = session(&[]).unwrap();
        for filter in ["", " WHERE FALSE"] {
            let sql = format!(
                "SELECT t, stamp, DATEADD(second, 1, stamp) AS plus_one,
                ROW_NUMBER() OVER (ORDER BY i) AS rn, RANK() OVER (ORDER BY i) AS rk,
                SPLIT('a,b', ',') AS parts, TRY_TO_NUMBER('1.60',4,2) AS amount,
                LAST_DAY(stamp) AS month_end, COALESCE(t, TIME '00:00:00') AS computed_time
                FROM (VALUES (1, TIME '23:59:59.999999', TIMESTAMP '1969-12-31 23:59:59.999999'),
                             (2, NULL, NULL)) src(i,t,stamp){filter} ORDER BY i"
            );
            let types = crate::variant::TypeCatalog::empty();
            let mut stmt = parse_bound(&sql, &SecurityContext::default()).unwrap();
            crate::variant::rewrite_statement(&mut stmt, &types).unwrap();
            let DFStatement::Statement(stmt) = stmt else {
                panic!()
            };
            let Statement::Query(mut query) = *stmt else {
                panic!()
            };
            let inferred = crate::variant::query_columns(&mut query, &types).unwrap();
            let df = ctx.sql(&query.to_string()).await.unwrap();
            let schema = df.clone().create_physical_plan().await.unwrap().schema();
            let names = schema
                .fields()
                .iter()
                .zip(inferred)
                .map(|(field, column)| {
                    ctas_logical_type(field, crate::variant::variant_kind_of(&column.logical_type))
                        .unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                names,
                [
                    "TIME",
                    "TIMESTAMP_NTZ",
                    "TIMESTAMP_NTZ",
                    "BIGINT",
                    "BIGINT",
                    "ARRAY",
                    "NUMBER(4,2)",
                    "DATE",
                    "TIME"
                ]
            );
            let batches = df.collect().await.unwrap();
            let batch = datafusion::arrow::compute::concat_batches(&schema, &batches).unwrap();
            let stored = write_and_read(&batch, &names).await;
            if !filter.is_empty() {
                assert_eq!(batch.num_rows(), 0);
                assert!(stored.is_none());
                continue;
            }
            let stored = stored.unwrap();
            let ts = DataType::Timestamp(Microsecond, None);
            for (i, target, expected) in [
                (
                    0,
                    DataType::Time64(Microsecond),
                    Arc::new(Time64MicrosecondArray::from(vec![
                        Some(86_399_999_999),
                        None,
                    ])) as ArrayRef,
                ),
                (
                    1,
                    ts.clone(),
                    Arc::new(TimestampMicrosecondArray::from(vec![Some(-1), None])),
                ),
                (
                    2,
                    ts,
                    Arc::new(TimestampMicrosecondArray::from(vec![Some(999_999), None])),
                ),
                (3, DataType::Int64, Arc::new(Int64Array::from(vec![1, 2]))),
                (4, DataType::Int64, Arc::new(Int64Array::from(vec![1, 2]))),
                (
                    8,
                    DataType::Time64(Microsecond),
                    Arc::new(Time64MicrosecondArray::from(vec![86_399_999_999, 0])),
                ),
            ] {
                let actual = stored.column(i);
                assert_eq!(*actual.data_type(), target);
                assert_eq!(actual.as_ref(), expected.as_ref());
            }
        }
    }
    // Exercise the Iceberg schema, hidden row identity and production file writer
    // without a catalog, external storage or a published table.
    async fn write_and_read(batch: &RecordBatch, names: &[String]) -> Option<RecordBatch> {
        use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        use iceberg::spec::{FormatVersion, TableMetadataBuilder, UnboundPartitionSpec};
        let columns = batch
            .schema()
            .fields()
            .iter()
            .zip(names)
            .map(|(field, name)| ColumnSpec {
                name: field.name().clone(),
                logical_type: name.clone(),
                nullable: field.is_nullable(),
            })
            .collect::<Vec<_>>();
        let (fields, id) = initial_table_fields(&columns, true).unwrap();
        let id = id.unwrap();
        let schema = Schema::builder().with_fields(fields).build().unwrap();
        let meta = TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            "/ctas".to_owned(),
            FormatVersion::V2,
            HashMap::from([(
                crate::row_identity::FIELD_ID_PROPERTY.to_owned(),
                id.to_string(),
            )]),
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        let table = Table::builder()
            .metadata(meta)
            .identifier(TableIdent::new(
                NamespaceIdent::new("ns".to_owned()),
                "test".to_owned(),
            ))
            .file_io(iceberg::io::FileIO::new_with_memory())
            .runtime(iceberg::Runtime::current())
            .build()
            .unwrap();
        let physical = table.metadata().current_schema();
        let logical =
            crate::row_identity::logical_schema(table.metadata(), physical.clone()).unwrap();
        let target = Arc::new(iceberg::arrow::schema_to_arrow_schema(&logical).unwrap());
        let data = batch
            .columns()
            .iter()
            .zip(target.fields())
            .map(|(a, f)| cast_ctas_column(a, f.data_type()).unwrap())
            .collect();
        let converted = RecordBatch::try_new(target, data).unwrap();
        let batches = crate::row_identity::assign(physical, id, vec![converted.clone()]).unwrap();
        let evidence = Evidence {
            operation: shirokuma_core::id::OperationId(13),
            child: 1,
        };
        let files = dml::write_data_files(&table, batches, &evidence)
            .await
            .unwrap();
        if batch.num_rows() == 0 {
            assert!(files.is_empty());
            return None;
        }
        assert_eq!(files.len(), 1);
        let bytes = table
            .file_io()
            .new_input(files[0].file_path())
            .unwrap()
            .read()
            .await
            .unwrap();
        let mut reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
            .unwrap()
            .build()
            .unwrap();
        let restored = reader.next().unwrap().unwrap();
        assert!(reader.next().is_none());
        for (i, original) in converted.columns().iter().enumerate() {
            assert_eq!(original.as_ref(), restored.column(i).as_ref());
        }
        Some(restored)
    }
}
