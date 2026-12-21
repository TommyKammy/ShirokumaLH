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
            } => {
                if let Some(creds) = &s.credentials {
                    if !*external {
                        return Err(invalid("Internal stages cannot use credentials."));
                    }
                    *sealed = Some(creds.values["AWS_SECRET_KEY"].clone());
                }
                if let Some(location) = &s.url {
                    *url = Some(location.clone())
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
                ..
            } => {
                let mut props = Options::new();
                if let Some(url) = url {
                    props.insert("URL".into(), url.clone());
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
