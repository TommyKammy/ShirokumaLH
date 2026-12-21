use super::*;

impl Control<'_> {
    /// False means DROP FUNCTION IF EXISTS did not match a signature.
    pub(super) fn check_signature(
        &self,
        cmd: &Command,
        p: &Principal,
        ctx: NameContext,
    ) -> Result<bool> {
        let (name, types) = match cmd {
            Command::Drop {
                name,
                signature: Some(types),
                ..
            }
            | Command::Describe {
                name,
                signature: Some(types),
                ..
            } => (name, types),
            Command::Grant { on, .. }
            | Command::Revoke { on, .. }
            | Command::GrantOwnership { on, .. }
            | Command::ShowGrants {
                target: ShowGrants::On(on),
            } => {
                let GrantOn::Object {
                    name,
                    signature: Some(types),
                    ..
                } = on
                else {
                    return Ok(true);
                };
                (name, types)
            }
            _ => return Ok(true),
        };
        let target = object_name(name)?;
        let optional = matches!(
            cmd,
            Command::Drop {
                if_exists: true,
                ..
            }
        );
        let id = match self.catalog.resolve(p, ObjectKind::Function, ctx, &target) {
            Err(e) if e.code == ErrorCode::ObjectNotFound && optional => return Ok(false),
            r => r?,
        };
        if let Some(Detail::Function { args, .. }) = self.catalog.object(id).map(|o| &o.detail)
            && args.iter().map(|(_, ty)| ty).eq(types)
        {
            return Ok(true);
        }
        if optional {
            Ok(false)
        } else {
            Err(Error::not_found(&target.to_sql()))
        }
    }
}

pub(super) fn signature(args: &[(String, String)]) -> String {
    format!(
        "({})",
        args.iter()
            .map(|(key, ty)| format!("{key} {ty}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub(super) fn description(detail: &Detail) -> ResultSet {
    let mut r = ResultSet::new(&[("property", ColumnType::Text), ("value", ColumnType::Text)]);
    let mut row = |key: &str, value: Option<String>| r.push(vec![key.into(), value.into()]);
    match detail {
        Detail::Sequence {
            start,
            next,
            increment,
        } => {
            row("start", Some(start.to_string()));
            row("next_value", next.map(|x| x.to_string()));
            row("increment", Some(increment.to_string()));
        }
        Detail::Function {
            args,
            return_type,
            body,
            secure,
            ..
        } => {
            row("signature", Some(signature(args)));
            row("returns", Some(return_type.clone()));
            row("language", Some("SQL".into()));
            row("secure", Some(secure.to_string()));
            row("body", (!body.is_empty()).then(|| body.clone()));
        }
        _ => {}
    }
    r
}

/// Reject free caller columns and check nested USAGE with only the future
/// owner's role. The binder repeats these checks on every invocation.
pub(super) fn validate(
    catalog: &Catalog,
    owner: &Principal,
    ctx: NameContext,
    target: &ObjectName,
    expr: &sqlparser::ast::Expr,
    args: &[(String, String)],
) -> Result<()> {
    use crate::classify::normalize_ident;
    use sqlparser::ast::Expr;
    struct Check<'a> {
        catalog: &'a Catalog,
        owner: &'a Principal,
        ctx: NameContext,
        existing: Option<ObjectId>,
        args: &'a [(String, String)],
        level: usize,
    }
    impl Check<'_> {
        fn check(&self, e: &Expr) -> Result<()> {
            let scalar = || {
                Error::new(
                    ErrorCode::SyntaxError,
                    "Expected a scalar SQL function body.",
                )
            };
            let (kind, parts) = match e {
                Expr::Identifier(i) if self.level == 0 => {
                    let key = normalize_ident(i);
                    if !self.args.iter().any(|(name, _)| name == &key) {
                        return Err(Error::not_found(&key));
                    }
                    return Ok(());
                }
                Expr::CompoundIdentifier(ids)
                    if ids.last().is_some_and(|i| normalize_ident(i) == "NEXTVAL") =>
                {
                    (
                        ObjectKind::Sequence,
                        ids[..ids.len() - 1].iter().map(normalize_ident).collect(),
                    )
                }
                Expr::CompoundIdentifier(_) if self.level == 0 => return Err(scalar()),
                Expr::Function(f) => {
                    let parts = normalize_name(&f.name).ok_or_else(scalar)?;
                    if let [key] = parts.as_slice()
                        && crate::functions::builtin(key).is_some()
                    {
                        if self.level == 0
                            && (f.over.is_some() || crate::functions::aggregate_or_window(key))
                        {
                            return Err(scalar());
                        }
                        return Ok(());
                    }
                    (ObjectKind::Function, parts)
                }
                _ => return Ok(()),
            };
            let id =
                self.catalog
                    .resolve(self.owner, kind, self.ctx, &object_name(&Name(parts))?)?;
            if self.existing == Some(id) {
                return Err(scalar());
            }
            self.catalog
                .check_privilege(self.owner, id, Privilege::Usage)?;
            Ok(())
        }
    }
    impl Visitor for Check<'_> {
        type Break = Error;
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<Error> {
            self.level += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<Error> {
            self.level -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<Error> {
            match self.check(e) {
                Ok(()) => ControlFlow::Continue(()),
                Err(e) => ControlFlow::Break(e),
            }
        }
    }
    let existing = catalog.lookup(ObjectKind::Function, ctx.schema, target.name());
    match expr.visit(&mut Check {
        catalog,
        owner,
        ctx,
        existing,
        args,
        level: 0,
    }) {
        ControlFlow::Break(err) => Err(err),
        ControlFlow::Continue(()) => Ok(()),
    }
}
