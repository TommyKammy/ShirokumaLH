//! Frozen query inputs and output columns for a new, unpublished table.
use super::*;
use datafusion::arrow::datatypes::DataType;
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
        let inferred_variants: Vec<Option<String>> = if inferred.len() == physical_fields.len() {
            inferred
                .iter()
                .map(|c| crate::variant::variant_kind_of(&c.logical_type).map(str::to_string))
                .collect()
        } else {
            vec![None; physical_fields.len()]
        };
        let columns = physical_fields
            .iter()
            .zip(inferred_variants)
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
            let mut batches = Vec::new();
            for batch in result.batches {
                let mut cols: Vec<ArrayRef> = Vec::with_capacity(target.fields().len());
                for (i, (column, field)) in batch.columns().iter().zip(target.fields()).enumerate()
                {
                    let mut col = if vectors.iter().any(|v| v.name == field.name().as_str()) {
                        crate::vector_storage::coerce_vector_array(column, field)?
                    } else {
                        cast_with_options(
                            column,
                            field.data_type(),
                            &CastOptions {
                                safe: false,
                                ..Default::default()
                            },
                        )?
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

fn ctas_logical_type(f: &Field, variant: Option<&str>) -> Result<String> {
    use DataType::*;
    if let Some(kind) = variant {
        return Ok(kind.to_string());
    }
    Ok(match f.data_type() {
        Int8 | Int16 | Int32 | Int64 => "BIGINT".into(),
        Float32 | Float64 => "DOUBLE".into(),
        Decimal128(p, s) if *s >= 0 && (*s as u8) <= *p && *p <= 38 => {
            format!("NUMBER({p},{s})")
        }
        Utf8 | LargeUtf8 | Utf8View => "VARCHAR".into(),
        Binary | LargeBinary | BinaryView => "BINARY".into(),
        Boolean => "BOOLEAN".into(),
        Date32 | Date64 => "DATE".into(),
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
                "Unsupported CTAS output type {other}; CTAS supports DATE but not TIMESTAMP or TIME."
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
        for ty in [
            DataType::Timestamp(datafusion::arrow::datatypes::TimeUnit::Microsecond, None),
            DataType::Time64(datafusion::arrow::datatypes::TimeUnit::Microsecond),
        ] {
            let err = ctas_logical_type(&field(ty.clone()), None).unwrap_err();
            assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{ty}: {err}");
            assert!(err.message.contains("TIMESTAMP or TIME"), "{err}");
        }
        assert_eq!(
            ctas_logical_type(&field(DataType::Utf8), Some("VARIANT")).unwrap(),
            "VARIANT"
        );
    }
}
