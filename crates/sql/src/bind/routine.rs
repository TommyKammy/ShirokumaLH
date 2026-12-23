use super::*;
use sqlparser::ast::{FunctionArg, FunctionArgExpr, Visitor};

fn user_function(name: &SqlObjectName) -> Option<Vec<String>> {
    let parts = normalize_name(name)?;
    if (parts.len() == 1 && crate::functions::builtin(&parts[0]).is_some())
        || crate::history::is_function(&parts)
        || (parts.len() == 3 && parts[..2] == crate::functions::CORTEX_SCHEMA)
    {
        return None;
    }
    Some(parts)
}

/// Preserve the public projection name before expansion. The engine must never
/// derive an Arrow field name from a private function body.
pub(super) fn needs_alias(e: &Expr) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();
        fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
            match e {
                Expr::Function(f) => {
                    let metadata = normalize_name(&f.name).is_some_and(|parts| {
                        matches!(parts.as_slice(), [key] if matches!(key.as_str(), "GET_DDL" | "LAST_QUERY_ID"))
                    });
                    if metadata || user_function(&f.name).is_some() {
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                }
                Expr::CompoundIdentifier(ids)
                    if ids.last().is_some_and(|i| normalize_ident(i) == "NEXTVAL") =>
                {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    sqlparser::ast::Visit::visit(e, &mut Find).is_break()
}

// Arguments and nested bodies have already been rewritten. Follow generated
// call names too, so wrapping NEXTVAL in a zero-argument UDF cannot duplicate it.
fn uses_sequence(expr: &Expr, calls: &BTreeSet<String>) -> bool {
    sqlparser::ast::visit_expressions(expr, |e| {
        if let Expr::Function(f) = e
            && let Some(parts) = normalize_name(&f.name)
            && let [name] = parts.as_slice()
            && (name.starts_with("__LH_NEXT_") || calls.contains(name))
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break()
}

fn cast(value: Expr, ty: &str) -> Result<Expr> {
    let ty = match ty {
        "INT" | "INTEGER" | "TINYINT" | "BYTEINT" | "SMALLINT" => "BIGINT",
        "STRING" | "TEXT" => "VARCHAR",
        "NUMBER" => "DECIMAL(38,0)",
        _ => ty,
    };
    let mut cast = query::parse_expr(&format!("CAST(NULL AS {ty})"))?;
    let Expr::Cast { expr, .. } = &mut cast else {
        return Err(Error::internal("invalid function cast"));
    };
    **expr = value;
    Ok(cast)
}

impl Rewriter<'_, '_> {
    fn routine_id(&self, kind: ObjectKind, parts: &[String]) -> Result<ObjectId> {
        let catalog = self.binder.catalog;
        let name = ObjectName::new(parts.iter().map(|s| ident(s)).collect::<Result<_>>()?)?;
        let id = catalog.resolve(&self.principal, kind, self.ctx, &name)?;
        catalog.check_privilege(&self.principal, id, Privilege::Usage)?;
        let o = catalog
            .object(id)
            .ok_or_else(|| Error::internal("missing routine"))?;
        self.binder
            .object_versions
            .borrow_mut()
            .insert(id, o.version);
        Ok(id)
    }

    pub(super) fn expand_routine(&mut self, e: &mut Expr) -> Result<()> {
        if let Expr::CompoundIdentifier(ids) = e
            && ids.last().is_some_and(|i| i.value == "NEXTVAL")
        {
            self.binder.cache_volatile.set(true);
            self.binder.spend()?;
            let parts = ids[..ids.len() - 1]
                .iter()
                .map(normalize_ident)
                .collect::<Vec<_>>();
            let id = self.routine_id(ObjectKind::Sequence, &parts)?;
            let key = format!("{:032x}", id.0);
            let version = self.binder.object_versions.borrow()[&id];
            self.binder
                .sequences
                .borrow_mut()
                .insert(key.clone(), version);
            *e = query::parse_expr(&format!("__lh_next_{key}({})", self.binder.budget.get()))?;
            return Ok(());
        }
        let Expr::Function(f) = e else { return Ok(()) };
        if let Some(parts) = normalize_name(&f.name)
            && let [key] = parts.as_slice()
            && matches!(key.as_str(), "GET_DDL" | "LAST_QUERY_ID")
        {
            if !self.system_read || self.depth != 0 {
                return Err(crate::history::denied());
            }
            self.binder.time_dependent_policy.set(true);
            if key == "GET_DDL" {
                let ddl = crate::metadata::ddl(self.binder.catalog, &self.principal, self.ctx, f)?;
                // Keep arbitrary quotes and the resolved definition out of the rewritten SQL.
                let mut rows = shirokuma_contracts::result::ResultSet::new(&[(
                    "DDL",
                    shirokuma_contracts::result::ColumnType::Text,
                )]);
                rows.push(vec![ddl.into()]);
                let v = crate::metadata::table(
                    format!("SHIROKUMA.HISTORY_INTERNAL.DDL_{}", self.views.len()),
                    rows,
                );
                *e = query::parse_expr(&format!("(SELECT DDL FROM {})", v.name))?;
                self.views.push(v);
            } else {
                let v = crate::metadata::saved(f, key, self.binder.invoker, self.binder.catalog)?;
                *e = query::parse_expr(&format!("(SELECT QUERY_ID FROM {})", v.name))?;
                if !self.views.iter().any(|other| other.name == v.name) {
                    self.views.push(v);
                }
            }
            return Ok(());
        }
        let Some(parts) = user_function(&f.name) else {
            return Ok(());
        };
        self.binder.spend()?;
        if self.depth >= MAX_DEPTH {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "SQL functions are nested too deeply.",
            ));
        }
        let id = self.routine_id(ObjectKind::Function, &parts)?;
        let o = self
            .binder
            .catalog
            .object(id)
            .ok_or_else(|| Error::internal("missing function"))?;
        let Detail::Function {
            args,
            body,
            secure,
            return_type,
            referenced,
        } = &o.detail
        else {
            return Err(Error::internal("not a function"));
        };
        let actual = query::arguments(f)
            .filter(|a| a.len() == args.len())
            .ok_or_else(|| Error::new(ErrorCode::SyntaxError, "Invalid SQL function arguments."))?;
        let visible = !*secure || self.binder.invoker.all().contains(&o.owner);
        if !visible {
            self.binder.protected_function.set(true)
        }
        // Actual arguments have already been visited under the caller. Rewrite
        // the definition separately before inserting any caller expressions.
        let mut r = Rewriter::new(
            self.binder,
            Principal::role(o.owner),
            self.binder.context_of(id),
            self.depth + 1,
        );
        r.policy_body = self.policy_body;
        let mut value = redact_unless(visible, query::parse_expr(body))?;
        if o.cloned_from.is_some() {
            redact_unless(visible, r.bind_ids(&value, referenced))?
        }
        redact_unless(visible, r.rewrite(&mut value))?;
        let isolated = !r.tables.is_empty() || !r.views.is_empty();
        let mut typed = Vec::new();
        for ((_, ty), arg) in args.iter().zip(actual) {
            let FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)) = arg else {
                return Err(Error::new(
                    ErrorCode::SyntaxError,
                    "Expected positional SQL function arguments.",
                ));
            };
            if isolated && !matches!(arg, Expr::Value(_)) {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "A table-reading SQL function requires literal arguments.",
                ));
            }
            if uses_sequence(arg, &self.binder.sequence_calls.borrow()) {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "NEXTVAL in SQL function arguments is not supported.",
                ));
            }
            typed.push(cast(arg.clone(), ty)?.to_string());
        }
        let key = format!("__lh_call_{}", self.binder.functions.borrow().len());
        if uses_sequence(&value, &self.binder.sequence_calls.borrow()) {
            self.binder
                .sequence_calls
                .borrow_mut()
                .insert(key.to_ascii_uppercase());
        }
        self.binder.functions.borrow_mut().insert(
            key.clone(),
            shirokuma_contracts::scope::SqlFunction {
                parameters: args.iter().map(|(name, _)| name.clone()).collect(),
                expression: cast(value, return_type)?.to_string(),
            },
        );
        value = query::parse_expr(&format!("{key}({})", typed.join(",")))?;
        if isolated {
            if self.policy_body {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "A policy cannot invoke a table-reading SQL function.",
                ));
            }
            // Only a one-column scalar result is registered in the outer session.
            // No table provider authorized as the owner enters the caller's scope.
            let name = format!("SHIROKUMA.FUNCTION_INTERNAL.F{}", self.binder.budget.get());
            self.binder.spend()?;
            self.views.push(ViewBinding {
                name: name.clone(),
                sql: format!("SELECT {value} AS RESULT_VALUE"),
                secure: *secure,
                visible,
                bindings: r.tables,
                views: r.views,
                column_types: vec![],
                metadata: None,
                row_access: None,
                row_access_mapping: Vec::new(),
            });
            value = query::parse_expr(&format!("(SELECT RESULT_VALUE FROM {name})"))?;
        }
        *e = value;
        Ok(())
    }
}
