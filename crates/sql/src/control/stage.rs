use super::*;
use shirokuma_contracts::command::{CreateMode, StorageOptions};
use std::collections::BTreeMap;

type Options = BTreeMap<String, String>;
fn invalid(msg: &str) -> Error {
    Error::new(ErrorCode::InvalidParameterValue, msg)
}
pub fn validate(options: &Options) -> Result<()> {
    let ty = options
        .get("TYPE")
        .ok_or_else(|| invalid("Missing file format type"))?;
    for key in options.keys() {
        let allowed = match key.as_str() {
            "TYPE"
            | "COMPRESSION"
            | "NULL_IF"
            | "TRIM_SPACE"
            | "REPLACE_INVALID_CHARACTERS"
            | "BINARY_FORMAT" => true,
            "STRIP_OUTER_ARRAY" | "STRIP_NULL_VALUES" | "ALLOW_DUPLICATE" | "ENABLE_OCTAL"
            | "IGNORE_UTF8_ERRORS" => ty == "JSON",
            "BINARY_AS_TEXT" | "USE_LOGICAL_TYPE" | "USE_VECTORIZED_SCANNER" => ty == "PARQUET",
            "MULTI_LINE"
            | "SKIP_BYTE_ORDER_MARK"
            | "DATE_FORMAT"
            | "TIMESTAMP_FORMAT"
            | "TIME_FORMAT" => ty != "PARQUET",
            _ => ty == "CSV",
        };
        if !allowed {
            return Err(invalid("Option is not supported by this file format."));
        }
    }
    if options.get("PARSE_HEADER").is_some_and(|v| v == "TRUE")
        && options.contains_key("SKIP_HEADER")
    {
        return Err(invalid("PARSE_HEADER conflicts with SKIP_HEADER."));
    }
    Ok(())
}

impl Control<'_> {
    pub(super) fn storage(
        &mut self,
        object_type: ObjectType,
        name: &Name,
        mode: Option<CreateMode>,
        if_exists: bool,
        s: &StorageOptions,
    ) -> Result<Outcome> {
        let p = self.principal();
        let kind = object_kind(object_type);
        let target = object_name(name)?;
        let ctx = self.ctx();
        let mut id = None;
        let mut detail = if mode.is_none() {
            let old = match self.catalog.resolve(&p, kind, ctx, &target) {
                Err(e) if if_exists && e.code == ErrorCode::ObjectNotFound => {
                    return Ok(Outcome::Done(ok()));
                }
                other => other?,
            };
            self.catalog
                .check_privilege(&p, old, Privilege::Ownership)?;
            id = Some(old);
            self.catalog
                .object(old)
                .ok_or_else(|| Error::not_found("storage object"))?
                .detail
                .clone()
        } else if kind == ObjectKind::FileFormat {
            Detail::FileFormat {
                options: Options::new(),
            }
        } else {
            Detail::Stage {
                external: s.url.is_some(),
                url: None,
                sealed: None,
                format: None,
                options: Options::new(),
                integration: None,
            }
        };
        match &mut detail {
            Detail::FileFormat { options } => {
                if mode.is_none() && s.options.contains_key("TYPE") {
                    return Err(invalid("Replace the file format to change TYPE."));
                }
                options.extend(s.options.clone());
                validate(options)?;
            }
            Detail::Stage {
                external,
                url,
                sealed,
                format,
                options,
                integration,
            } => {
                if s.credentials.is_some() && s.integration.is_some() {
                    return Err(invalid("Choose credentials or a storage integration."));
                }
                if let Some(location) = &s.url {
                    *url = Some(location.clone())
                }
                if let Some(integ) = &s.integration {
                    if !*external {
                        return Err(invalid("Internal stages cannot use a storage integration."));
                    }
                    let iid = self.catalog.resolve(
                        &p,
                        ObjectKind::StorageIntegration,
                        ctx,
                        &object_name(integ)?,
                    )?;
                    self.catalog.check_privilege(&p, iid, Privilege::Usage)?;
                    let location = url.as_deref().ok_or_else(|| {
                        invalid("External stages require URL and storage integration.")
                    })?;
                    let (enabled, allowed) = match self.catalog.object(iid).map(|o| &o.detail) {
                        Some(Detail::StorageIntegration(detail)) => {
                            (detail.enabled, detail.allowed_locations.clone())
                        }
                        _ => return Err(invalid("Invalid storage integration.")),
                    };
                    if !enabled {
                        return Err(Error::new(
                            ErrorCode::InsufficientPrivileges,
                            "The storage integration is disabled.",
                        ));
                    }
                    if !crate::stage::integration_allows(&allowed, location) {
                        return Err(invalid(
                            "The stage location is outside the storage integration's allowed locations.",
                        ));
                    }
                    *integration = Some(iid);
                    *sealed = None;
                } else if *external && integration.is_some() && s.url.is_some() {
                    let iid = integration.unwrap();
                    let location = url.as_deref().unwrap_or_default();
                    let (enabled, allowed) = match self.catalog.object(iid).map(|o| &o.detail) {
                        Some(Detail::StorageIntegration(detail)) => {
                            (detail.enabled, detail.allowed_locations.clone())
                        }
                        _ => return Err(invalid("Invalid storage integration.")),
                    };
                    if !enabled {
                        return Err(Error::new(
                            ErrorCode::InsufficientPrivileges,
                            "The storage integration is disabled.",
                        ));
                    }
                    if !crate::stage::integration_allows(&allowed, location) {
                        return Err(invalid(
                            "The stage location is outside the storage integration's allowed locations.",
                        ));
                    }
                }
                if let Some(creds) = &s.credentials {
                    if !*external {
                        return Err(invalid("Internal stages cannot use credentials."));
                    }
                    *sealed = Some(creds.values["AWS_SECRET_KEY"].clone());
                    *integration = None;
                }
                if let Some(ff) = &s.format {
                    let ff =
                        self.catalog
                            .resolve(&p, ObjectKind::FileFormat, ctx, &object_name(ff)?)?;
                    self.catalog.check_privilege(&p, ff, Privilege::Usage)?;
                    *format = Some(ff);
                    options.clear();
                } else if !s.options.is_empty() {
                    validate(&s.options)?;
                    *format = None;
                    options.clone_from(&s.options);
                }
            }
            _ => return Err(Error::internal("Invalid storage detail")),
        }
        if let Some(old) = id {
            self.catalog
                .alter_storage(&p, old, detail, s.comment.clone())?;
            return Ok(Outcome::Done(ok()));
        }
        let mut new =
            NewObject::new(kind, target, detail).mode(names::create_mode(mode.unwrap_or_default()));
        new.comment = s.comment.clone();
        self.create_simple(&p, ctx, new)
    }

    pub(super) fn storage_description(
        &self,
        p: &Principal,
        o: &Object,
    ) -> Result<(String, Options)> {
        self.catalog.check_privilege(
            p,
            o.id,
            shirokuma_core::privilege::read_privilege(o.kind, o.detail.is_external_stage()),
        )?;
        match &o.detail {
            Detail::Stage {
                external,
                url,
                format,
                options,
                integration,
                ..
            } => {
                let mut props = Options::new();
                if let Some(url) = url {
                    props.insert("URL".into(), url.clone());
                }
                if let Some(iid) = integration {
                    let roles = self.catalog.role_set(p)?;
                    let shown = if self.catalog.is_visible(roles.all(), *iid) {
                        self.catalog.qualified_name(*iid)
                    } else {
                        "[REDACTED]".to_string()
                    };
                    props.insert("STORAGE_INTEGRATION".into(), shown);
                }
                if let Some(fid) = format
                    && self
                        .catalog
                        .check_privilege(p, *fid, Privilege::Usage)
                        .is_ok()
                {
                    props.insert("FILE_FORMAT".into(), self.catalog.qualified_name(*fid));
                }
                for (k, v) in options {
                    props.insert(format!("FILE_FORMAT.{k}"), v.clone());
                }
                Ok((
                    if *external { "EXTERNAL" } else { "INTERNAL" }.into(),
                    props,
                ))
            }
            Detail::FileFormat { options } => {
                let mut props = options.clone();
                Ok((props.remove("TYPE").unwrap_or_default(), props))
            }
            _ => Err(Error::internal("Invalid storage object")),
        }
    }
}
