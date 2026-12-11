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
            for binding in view.bindings.iter_mut().chain(&mut view.row_access_mapping) {
                self.freeze_table(binding, versions).await?;
            }
            for nested in &mut view.views {
                self.freeze_view(nested, versions).await?;
            }
            Ok(())
        })
    }

    pub async fn plan_ctas(&self, sql: String, mut scope: StatementScope) -> Result<CtasPlan> {
        let _ticket = crate::runtime::admit().await;
        crate::cancel::admitted();
        let DFStatement::Statement(stmt) = parse_one(&sql)? else {
            return Err(EngineError::syntax("Expected SELECT"));
        };
        let Statement::Query(query) = *stmt else {
            return Err(EngineError::syntax("Expected SELECT"));
        };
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
        let columns = physical
            .schema()
            .fields()
            .iter()
            .map(|f| {
                use DataType::*;
                let logical_type = match f.data_type() {
                    Int8 | Int16 | Int32 | Int64 => "BIGINT".into(),
                    Float32 | Float64 => "DOUBLE".into(),
                    Decimal128(p, s) if *s >= 0 && (*s as u8) <= *p && *p <= 38 => {
                        format!("NUMBER({p},{s})")
                    }
                    Utf8 | LargeUtf8 | Utf8View => "VARCHAR".into(),
                    Binary | LargeBinary | BinaryView => "BINARY".into(),
                    Boolean => "BOOLEAN".into(),
                    Date32 => "DATE".into(),
                    other => {
                        return Err(EngineError::unsupported(format!(
                            "Unsupported CTAS output type {other}"
                        )));
                    }
                };
                Ok(ColumnSpec {
                    name: f.name().clone(),
                    logical_type,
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
