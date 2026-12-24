//! Stage resolution and access checks shared by stage operations, COPY and stage queries.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use shirokuma_contracts::command::{Name, StageKind};
use shirokuma_core::catalog::{Catalog, Detail, Principal, RoleSet, StorageIntegrationDetail};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::ObjectName;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use shirokuma_core::session::Session;
use sqlparser::ast::{Expr, TableFactor, Visit, Visitor};

use crate::classify::normalize_ident;
use crate::control::validate_file_format;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StagePrivilege {
    Read,
    Write,
}

#[derive(Clone, Debug)]
pub struct ResolvedStage {
    pub id: ObjectId,
    pub kind: StageKind,
    pub version: u64,
    pub root: String,
    pub external: bool,
    pub url: Option<String>,
    pub sealed: Option<String>,
    pub integration: Option<ObjectId>,
    pub integration_version: Option<u64>,
    pub stage_format: Option<ObjectId>,
    pub inline_options: BTreeMap<String, String>,
    pub revision: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct StageFormat {
    pub options: BTreeMap<String, String>,
    pub format: Option<ObjectId>,
    pub format_version: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageQuerySpec {
    pub kind: StageKind,
    pub name: Name,
    pub path: String,
    pub format: Option<Name>,
    pub max_column: u32,
}

#[derive(Clone, Debug)]
pub struct ResolvedStageQuery {
    pub spec: StageQuerySpec,
    pub stage: ResolvedStage,
    pub format: StageFormat,
    pub revision: String,
}

pub fn safe_path(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains("//")
        && !path.split('/').any(|s| matches!(s, "." | ".."))
        && !path.chars().any(|c| c.is_control() || "\\?#%".contains(c))
}

/// Parse `s3://bucket/prefix` and validate the bucket and path.
pub fn parse_s3_location(location: &str) -> Result<(String, String)> {
    let rest = location.strip_prefix("s3://").ok_or_else(|| {
        Error::new(
            ErrorCode::InvalidParameterValue,
            "Expected s3://bucket/prefix.",
        )
    })?;
    if rest.contains(['?', '#', '\\']) || rest.chars().any(char::is_control) {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "Invalid S3 location.",
        ));
    }
    let mut split = rest.splitn(2, '/');
    let bucket = split.next().unwrap_or_default();
    let prefix = split.next().unwrap_or_default();
    if !(3..=63).contains(&bucket.len())
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b))
        || bucket.starts_with(['-', '.'])
        || bucket.ends_with(['-', '.'])
        || !safe_path(&format!("{bucket}/{prefix}"))
    {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "Invalid S3 location.",
        ));
    }
    Ok((bucket.to_string(), prefix.trim_end_matches('/').to_string()))
}

/// True only when the location is inside the allowed prefix on path-element boundaries.
pub fn integration_allows(allowed_locations: &[String], location: &str) -> bool {
    let Ok((bucket, prefix)) = parse_s3_location(location) else {
        return false;
    };
    allowed_locations.iter().any(|allowed| {
        let Ok((allowed_bucket, allowed_prefix)) = parse_s3_location(allowed) else {
            return false;
        };
        if bucket != allowed_bucket {
            return false;
        }
        allowed_prefix.is_empty()
            || prefix == allowed_prefix
            || prefix.starts_with(&format!("{allowed_prefix}/"))
    })
}

pub fn root_for_named(id: ObjectId) -> String {
    format!("stages/{:032x}/", id.0)
}

pub fn root_for_user(id: ObjectId) -> String {
    format!("stages/users/{:032x}/", id.0)
}

pub fn root_for_table(id: ObjectId) -> String {
    format!("stages/tables/{:032x}/", id.0)
}

fn integration_check(
    catalog: &Catalog,
    roles: &RoleSet,
    principal: &Principal,
    integration: ObjectId,
    location: &str,
) -> Result<(StorageIntegrationDetail, u64)> {
    let Some(obj) = catalog.object(integration) else {
        return Err(Error::not_found("INTEGRATION"));
    };
    if obj.kind != ObjectKind::StorageIntegration || !catalog.is_live(integration) {
        return Err(Error::not_found("INTEGRATION"));
    }
    let detail = match &obj.detail {
        Detail::StorageIntegration(detail) => detail.clone(),
        _ => return Err(Error::not_found("INTEGRATION")),
    };
    let _ = principal;
    catalog.check_privilege_with(roles, integration, Privilege::Usage)?;
    if !detail.enabled {
        return Err(Error::new(
            ErrorCode::InsufficientPrivileges,
            "The storage integration is disabled.",
        ));
    }
    if detail.provider != "S3" || !integration_allows(&detail.allowed_locations, location) {
        return Err(Error::new(
            ErrorCode::InsufficientPrivileges,
            "The stage location is outside the storage integration's allowed locations.",
        ));
    }
    Ok((detail, obj.version))
}

/// Resolve a stage reference and check its access privilege and integration state.
pub fn resolve_stage(
    catalog: &Catalog,
    session: &Session,
    kind: StageKind,
    name: &Name,
    path: &str,
    need: StagePrivilege,
) -> Result<ResolvedStage> {
    if !safe_path(path) {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "Invalid stage path.",
        ));
    }
    let p = catalog.principal(session);
    let roles = catalog.role_set(&p)?;
    match kind {
        StageKind::User => {
            if session.role_only {
                return Err(Error::not_found("@~"));
            }
            let user = session.user;
            if !catalog
                .object(user)
                .is_some_and(|o| o.kind == ObjectKind::User && o.is_active())
            {
                return Err(Error::not_found("@~"));
            }
            let o = catalog.object(user).ok_or_else(|| Error::not_found("@~"))?;
            let revision = format!("{:032x}:{}:user", user.0, o.version);
            Ok(ResolvedStage {
                id: user,
                kind,
                version: o.version,
                root: root_for_user(user),
                external: false,
                url: None,
                sealed: None,
                integration: None,
                integration_version: None,
                stage_format: None,
                inline_options: BTreeMap::new(),
                revision,
                label: "@~".into(),
            })
        }
        StageKind::Table => {
            let obj_name = crate::names::object_name(name)?;
            let id = catalog.resolve(&p, ObjectKind::Table, session.name_context(), &obj_name)?;
            catalog.check_privilege(&p, id, Privilege::Ownership)?;
            if !catalog.parents_usable(roles.all(), id) {
                return Err(Error::not_found(&obj_name.to_sql()));
            }
            let o = catalog.object(id).ok_or_else(|| Error::not_found("@%"))?;
            let revision = format!("{:032x}:{}:table", id.0, o.version);
            Ok(ResolvedStage {
                id,
                kind,
                version: o.version,
                root: root_for_table(id),
                external: false,
                url: None,
                sealed: None,
                integration: None,
                integration_version: None,
                stage_format: None,
                inline_options: BTreeMap::new(),
                revision,
                label: format!("@%{}", name.0.join(".")),
            })
        }
        StageKind::Named => {
            let obj_name = crate::names::object_name(name)?;
            let id = catalog.resolve(&p, ObjectKind::Stage, session.name_context(), &obj_name)?;
            let o = catalog
                .object(id)
                .ok_or_else(|| Error::not_found(&obj_name.to_sql()))?;
            let (external, url, sealed, format, options, integration) = match &o.detail {
                Detail::Stage {
                    external,
                    url,
                    sealed,
                    format,
                    options,
                    integration,
                } => (
                    *external,
                    url.clone(),
                    sealed.clone(),
                    *format,
                    options.clone(),
                    *integration,
                ),
                _ => return Err(Error::not_found(&obj_name.to_sql())),
            };
            if external {
                catalog.check_privilege(&p, id, Privilege::Usage)?;
            } else {
                let privilege = match need {
                    StagePrivilege::Read => Privilege::Read,
                    StagePrivilege::Write => Privilege::Write,
                };
                catalog.check_privilege(&p, id, privilege)?;
            }
            let (integration_version, url) = if let Some(integration) = integration {
                let location = url.as_deref().ok_or_else(|| {
                    Error::new(
                        ErrorCode::InvalidParameterValue,
                        "The external stage has no URL.",
                    )
                })?;
                let (_, iv) = integration_check(catalog, &roles, &p, integration, location)?;
                (Some(iv), url)
            } else {
                (None, url)
            };
            let revision = match integration {
                Some(integration) => format!(
                    "{:032x}:{}:{:032x}:{}",
                    id.0,
                    o.version,
                    integration.0,
                    integration_version.unwrap_or(0)
                ),
                None => format!("{:032x}:{}", id.0, o.version),
            };
            Ok(ResolvedStage {
                id,
                kind,
                version: o.version,
                root: if external {
                    String::new()
                } else {
                    root_for_named(id)
                },
                external,
                url,
                sealed,
                integration,
                integration_version,
                stage_format: format,
                inline_options: options,
                revision,
                label: format!("@{}", name.0.join(".")),
            })
        }
    }
}

/// Resolve the effective file format for a stage operation.
pub fn resolve_stage_format(
    catalog: &Catalog,
    session: &Session,
    stage: &ResolvedStage,
    format_override: Option<&Name>,
    options_override: Option<&BTreeMap<String, String>>,
) -> Result<StageFormat> {
    let p = catalog.principal(session);
    let (mut options, format_id, format_version) = if let Some(ff) = format_override {
        let name = crate::names::object_name(ff)?;
        let fid = catalog.resolve(&p, ObjectKind::FileFormat, session.name_context(), &name)?;
        catalog.check_privilege(&p, fid, Privilege::Usage)?;
        let o = catalog
            .object(fid)
            .ok_or_else(|| Error::not_found(&name.to_sql()))?;
        let Detail::FileFormat { options } = &o.detail else {
            return Err(Error::internal("not a file format"));
        };
        (options.clone(), Some(fid), Some(o.version))
    } else if let Some(options) = options_override.filter(|o| !o.is_empty()) {
        (options.clone(), None, None)
    } else if let Some(fid) = stage.stage_format {
        let o = catalog
            .object(fid)
            .filter(|o| o.kind == ObjectKind::FileFormat && catalog.is_live(fid))
            .ok_or_else(|| Error::not_found("FILE FORMAT"))?;
        catalog.check_privilege(&p, fid, Privilege::Usage)?;
        let Detail::FileFormat { options } = &o.detail else {
            return Err(Error::internal("not a file format"));
        };
        (options.clone(), Some(fid), Some(o.version))
    } else {
        (stage.inline_options.clone(), None, None)
    };
    options.entry("TYPE".into()).or_insert_with(|| "CSV".into());
    validate_file_format(&options)?;
    Ok(StageFormat {
        options,
        format: format_id,
        format_version,
    })
}

pub fn revision_with_format(stage: &ResolvedStage, format: &StageFormat) -> String {
    match format.format {
        Some(id) => format!(
            "{}:{:032x}:{}",
            stage.revision,
            id.0,
            format.format_version.unwrap_or(0)
        ),
        None => format!("{}:inline", stage.revision),
    }
}

fn parse_name(raw: &str) -> Result<Name> {
    let parsed = ObjectName::parse(raw, false)?;
    Ok(Name(
        parsed
            .parts()
            .iter()
            .map(|p| p.as_str().to_string())
            .collect(),
    ))
}

/// Parse a raw stage relation string (`@stage/path`, `@~/path`, `@%t/path`).
pub fn parse_stage_reference(raw: &str) -> Result<(StageKind, Name, String)> {
    let rest = raw
        .strip_prefix('@')
        .ok_or_else(|| Error::new(ErrorCode::SyntaxError, "Invalid stage reference."))?;
    let (kind, body) = if let Some(user) = rest.strip_prefix('~') {
        (StageKind::User, user)
    } else if let Some(table) = rest.strip_prefix('%') {
        (StageKind::Table, table)
    } else {
        (StageKind::Named, rest)
    };
    let (name_text, path) = match body.split_once('/') {
        Some((n, p)) => (n, p.to_string()),
        None => (body, String::new()),
    };
    if (kind != StageKind::User && name_text.is_empty())
        || (kind == StageKind::User && !name_text.is_empty())
        || !safe_path(&path)
    {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            "Invalid stage reference.",
        ));
    }
    let name = if kind == StageKind::User {
        Name(Vec::new())
    } else {
        parse_name(name_text)?
    };
    Ok((kind, name, path))
}

fn table_function_format(args: &sqlparser::ast::TableFunctionArgs) -> Result<Option<Name>> {
    let list = args.args.as_slice();
    let [arg] = list else {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Stage queries support only FILE_FORMAT => 'format_name'.",
        ));
    };
    let sqlparser::ast::FunctionArg::Named { name, arg, .. } = arg else {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Stage queries support only FILE_FORMAT => 'format_name'.",
        ));
    };
    if normalize_ident(name).as_str() != "FILE_FORMAT" {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Stage queries support only FILE_FORMAT => 'format_name'.",
        ));
    }
    let sqlparser::ast::FunctionArgExpr::Expr(Expr::Value(v)) = arg else {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Stage FILE_FORMAT expects a quoted format name.",
        ));
    };
    let sqlparser::ast::Value::SingleQuotedString(s) = &v.value else {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Stage FILE_FORMAT expects a quoted format name.",
        ));
    };
    Ok(Some(parse_name(s)?))
}

/// Reconstruct a stage relation from sqlparser's dot-separated object-name parts.
/// Path case is preserved verbatim because stage paths are case-sensitive object keys.
pub(crate) fn is_stage_name(name: &sqlparser::ast::ObjectName) -> Option<String> {
    let [first, rest @ ..] = name.0.as_slice() else {
        return None;
    };
    let sqlparser::ast::ObjectNamePart::Identifier(first) = first else {
        return None;
    };
    if !first.value.starts_with('@') {
        return None;
    }
    let mut raw = first.value.clone();
    for part in rest {
        let sqlparser::ast::ObjectNamePart::Identifier(ident) = part else {
            return None;
        };
        raw.push('.');
        raw.push_str(&ident.value);
    }
    Some(raw)
}

/// Inspect a query for a single stage source and positional column references.
pub fn inspect_stage_query(stmt: &sqlparser::ast::Statement) -> Result<Option<StageQuerySpec>> {
    // Stage references are a read-only top-level query feature. DML that
    // happens to contain a stage in a subquery must go through normal binding
    // and be rejected there instead of being routed as a stage query.
    if !matches!(stmt, sqlparser::ast::Statement::Query(_)) {
        return Ok(None);
    }
    struct Scanner {
        stage: Option<(StageKind, Name, String, Option<Name>)>,
        count: u32,
        max_column: u32,
        err: Option<Error>,
    }
    impl Visitor for Scanner {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if self.err.is_some() {
                return ControlFlow::Break(());
            }
            let TableFactor::Table { name, args, .. } = factor else {
                return ControlFlow::Continue(());
            };
            let Some(raw) = is_stage_name(name) else {
                return ControlFlow::Continue(());
            };
            self.count += 1;
            if self.count > 1 {
                self.err = Some(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "A statement can read only one stage source.",
                ));
                return ControlFlow::Break(());
            }
            let parsed = parse_stage_reference(&raw).and_then(|(kind, name, path)| {
                let format = match args {
                    Some(args) => table_function_format(args)?,
                    None => None,
                };
                Ok((kind, name, path, format))
            });
            match parsed {
                Ok(value) => self.stage = Some(value),
                Err(e) => {
                    self.err = Some(e);
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Expr::Value(value) = expr
                && let sqlparser::ast::Value::Placeholder(p) = &value.value
                && let Some(n) = p.strip_prefix('$').and_then(|s| s.parse::<u32>().ok())
            {
                if n == 0 {
                    self.err = Some(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "Stage columns start at $1.",
                    ));
                    return ControlFlow::Break(());
                }
                self.max_column = self.max_column.max(n);
            }
            ControlFlow::Continue(())
        }
    }
    let mut s = Scanner {
        stage: None,
        count: 0,
        max_column: 0,
        err: None,
    };
    let _ = stmt.visit(&mut s);
    if let Some(e) = s.err {
        return Err(e);
    }
    Ok(s.stage.map(|(kind, name, path, format)| StageQuerySpec {
        kind,
        name,
        path,
        format,
        max_column: s.max_column,
    }))
}

pub fn resolve_stage_query(
    catalog: &Catalog,
    session: &Session,
    spec: &StageQuerySpec,
) -> Result<ResolvedStageQuery> {
    let stage = resolve_stage(
        catalog,
        session,
        spec.kind,
        &spec.name,
        &spec.path,
        StagePrivilege::Read,
    )?;
    let format = resolve_stage_format(catalog, session, &stage, spec.format.as_ref(), None)?;
    let revision = revision_with_format(&stage, &format);
    Ok(ResolvedStageQuery {
        spec: spec.clone(),
        stage,
        format,
        revision,
    })
}

pub fn integration_detail(catalog: &Catalog, id: ObjectId) -> Option<&StorageIntegrationDetail> {
    match &catalog.object(id)?.detail {
        Detail::StorageIntegration(detail) => Some(detail),
        _ => None,
    }
}
