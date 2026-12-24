use super::*;
use shirokuma_contracts::command::{StageAction, StageCredentials, StageKind, StorageOptions};
use std::collections::BTreeMap;

impl Parser<'_> {
    pub(super) fn storage(
        &mut self,
        object_type: ObjectType,
        mode: Option<CreateMode>,
    ) -> Result<Command> {
        let if_exists = mode.is_none() && self.eat_words(&["IF", "EXISTS"]);
        let name = self.name()?;
        if mode.is_none() {
            if self.eat_words(&["RENAME", "TO"]) {
                return Ok(Command::Rename {
                    object_type,
                    if_exists,
                    name,
                    new_name: self.name()?,
                });
            }
            self.expect_word("SET")?;
            if self.at_end() {
                return Err(syntax("expected a storage setting"));
            }
        }
        let mut settings = Box::<StorageOptions>::default();
        let mut keys = std::collections::BTreeSet::new();
        while !self.at_end() {
            let key = self.ident()?;
            if !keys.insert(key.clone()) {
                return Err(syntax("duplicate setting"));
            }
            self.expect_symbol("=")?;
            if key == "COMMENT" {
                settings.comment = Some(self.string()?);
                continue;
            }
            if object_type == ObjectType::FileFormat {
                self.format_option(key, &mut settings.options)?;
                continue;
            }
            match key.as_str() {
                "URL" => {
                    let url = self.string()?;
                    let rest = url
                        .strip_prefix("s3://")
                        .ok_or_else(|| syntax("expected s3://bucket/prefix"))?;
                    let bucket = rest.split('/').next().unwrap_or_default();
                    if !(3..=63).contains(&bucket.len())
                        || !bucket.bytes().all(|b| {
                            b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b)
                        })
                        || !safe_path(rest)
                    {
                        return Err(syntax("invalid S3 location"));
                    }
                    settings.url = Some(url);
                }
                "CREDENTIALS" => {
                    let start = self
                        .peek()
                        .ok_or_else(|| syntax("expected credentials"))?
                        .start;
                    self.expect_symbol("(")?;
                    let mut values = BTreeMap::new();
                    while !self.eat_symbol(")") {
                        let k = self.ident()?;
                        if !matches!(k.as_str(), "AWS_KEY_ID" | "AWS_SECRET_KEY" | "AWS_TOKEN")
                            || values.contains_key(&k)
                        {
                            return Err(syntax("invalid S3 credential field"));
                        }
                        self.expect_symbol("=")?;
                        let value = self.string()?;
                        if value.is_empty() || value.len() > 16384 {
                            return Err(syntax("invalid credential length"));
                        }
                        values.insert(k, value);
                        self.eat_symbol(",");
                    }
                    if !values.contains_key("AWS_KEY_ID") || !values.contains_key("AWS_SECRET_KEY")
                    {
                        return Err(syntax("missing S3 credentials"));
                    }
                    settings.credentials = Some(StageCredentials {
                        start,
                        end: self.tokens[self.pos - 1].end,
                        values,
                    });
                }
                "FILE_FORMAT" => {
                    self.file_format(&mut settings)?;
                }
                "STORAGE_INTEGRATION" if object_type == ObjectType::Stage => {
                    settings.integration = Some(self.name()?);
                }
                _ => return Err(syntax("unknown stage setting")),
            }
        }
        if mode.is_some()
            && object_type == ObjectType::FileFormat
            && !settings.options.contains_key("TYPE")
        {
            return Err(syntax("file format needs TYPE"));
        }
        if object_type == ObjectType::Stage
            && (settings.credentials.is_some() && settings.integration.is_some())
        {
            return Err(syntax("choose CREDENTIALS or STORAGE_INTEGRATION"));
        }
        let external_auth = settings.credentials.is_some() || settings.integration.is_some();
        if (settings.url.is_some() && !external_auth)
            || (mode.is_some() && external_auth && settings.url.is_none())
        {
            return Err(syntax(
                "external stages require URL and credentials or integration",
            ));
        }
        Ok(Command::Storage {
            object_type,
            name,
            mode,
            if_exists,
            settings,
        })
    }

    fn format_name(&mut self) -> Result<Name> {
        if matches!(self.peek().map(|t| &t.kind), Some(Kind::Str(_))) {
            let sql = self.string()?;
            let mut p = Parser {
                tokens: tokenize(&sql)?,
                sql: &sql,
                ddl_v2: true,
                pos: 0,
            };
            let n = p.name()?;
            if p.peek().is_some() {
                return Err(syntax("invalid format name"));
            }
            Ok(n)
        } else {
            self.name()
        }
    }

    fn format_option(&mut self, k: String, options: &mut BTreeMap<String, String>) -> Result<()> {
        let v = match k.as_str() {
            "FIELD_DELIMITER"
            | "RECORD_DELIMITER"
            | "FIELD_OPTIONALLY_ENCLOSED_BY"
            | "ESCAPE"
            | "ESCAPE_UNENCLOSED_FIELD"
            | "DATE_FORMAT"
            | "TIME_FORMAT"
            | "TIMESTAMP_FORMAT"
            | "ENCODING"
            | "BINARY_FORMAT" => {
                if self.eat_word("NONE") {
                    "NONE".into()
                } else if self.eat_word("AUTO") {
                    "AUTO".into()
                } else {
                    self.string()?
                }
            }
            "NULL_IF" => {
                self.expect_symbol("(")?;
                let mut values = Vec::new();
                if !self.eat_symbol(")") {
                    loop {
                        values.push(format!("'{}'", self.string()?.replace('\'', "''")));
                        if !self.eat_symbol(",") {
                            break;
                        }
                    }
                    self.expect_symbol(")")?;
                }
                format!("({})", values.join(","))
            }
            "TYPE" | "COMPRESSION" => {
                let v = if matches!(self.peek().map(|t| &t.kind), Some(Kind::Str(_))) {
                    self.string()?.to_ascii_uppercase()
                } else {
                    self.ident()?
                };
                if !(if k == "TYPE" {
                    matches!(v.as_str(), "CSV" | "JSON" | "PARQUET")
                } else {
                    matches!(
                        v.as_str(),
                        "AUTO"
                            | "NONE"
                            | "GZIP"
                            | "BZ2"
                            | "BROTLI"
                            | "ZSTD"
                            | "DEFLATE"
                            | "RAW_DEFLATE"
                            | "SNAPPY"
                            | "LZO"
                    )
                }) {
                    return Err(syntax("unsupported format or compression"));
                }
                v
            }
            "SKIP_HEADER" => self.integer()?.to_string(),
            "TRIM_SPACE"
            | "SKIP_BLANK_LINES"
            | "MULTI_LINE"
            | "EMPTY_FIELD_AS_NULL"
            | "ERROR_ON_COLUMN_COUNT_MISMATCH"
            | "PARSE_HEADER"
            | "STRIP_OUTER_ARRAY"
            | "STRIP_NULL_VALUES"
            | "ALLOW_DUPLICATE"
            | "ENABLE_OCTAL"
            | "IGNORE_UTF8_ERRORS"
            | "REPLACE_INVALID_CHARACTERS"
            | "SKIP_BYTE_ORDER_MARK"
            | "BINARY_AS_TEXT"
            | "USE_LOGICAL_TYPE"
            | "USE_VECTORIZED_SCANNER" => self.boolean()?.to_string().to_ascii_uppercase(),
            _ => return Err(syntax("unknown file format option")),
        };
        if options.insert(k, v).is_some() {
            return Err(syntax("duplicate file format option"));
        }
        Ok(())
    }

    fn local_file(&mut self) -> Result<String> {
        let s = self.string()?;
        if !s
            .get(..7)
            .is_some_and(|h| h.eq_ignore_ascii_case("file://"))
            || s.len() == 7
            || s.chars().any(char::is_control)
        {
            return Err(syntax("expected file:// path"));
        }
        Ok(s[7..].into())
    }

    pub(super) fn stage_files(&mut self, verb: &str) -> Result<Command> {
        let action = match verb {
            "PUT" => StageAction::Put,
            "GET" => StageAction::Get,
            "RM" | "REMOVE" => StageAction::Remove,
            _ => StageAction::List,
        };
        let mut local = None;
        if action == StageAction::Put {
            local = Some(self.local_file()?)
        }
        let (name, stage_kind, path) = self.stage_location()?;
        if action == StageAction::Put {
            let file = local
                .as_deref()
                .unwrap_or_default()
                .rsplit('/')
                .next()
                .unwrap_or_default();
            if file.is_empty() || !safe_path(file) {
                return Err(syntax("PUT needs one file"));
            }
        }
        if action == StageAction::Get {
            if path.is_empty() || path.ends_with('/') {
                return Err(syntax("GET needs one file"));
            }
            local = Some(self.local_file()?);
        }
        let mut pattern = None;
        let mut overwrite = false;
        if matches!(action, StageAction::List | StageAction::Remove) {
            if self.eat_word("PATTERN") {
                self.expect_symbol("=")?;
                pattern = Some(self.string()?);
            }
        } else {
            let mut seen = std::collections::BTreeSet::new();
            while !self.at_end() {
                let k = self.ident()?;
                if !seen.insert(k.clone()) {
                    return Err(syntax("duplicate transfer setting"));
                }
                self.expect_symbol("=")?;
                match k.as_str() {
                    "OVERWRITE" => overwrite = self.boolean()?,
                    "AUTO_COMPRESS" if action == StageAction::Put && !self.boolean()? => (),
                    _ => return Err(unsupported("transfer option", "future")),
                }
            }
        }
        Ok(Command::StageFiles {
            action,
            name,
            stage_kind,
            path,
            local,
            pattern,
            overwrite,
        })
    }
}

fn safe_path(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains("//")
        && !path.split('/').any(|s| matches!(s, "." | ".."))
        && !path.chars().any(|c| c.is_control() || "\\?#%".contains(c))
}

impl Parser<'_> {
    fn stage_location(&mut self) -> Result<(Name, StageKind, String)> {
        self.expect_symbol("@")?;
        let kind = if self.eat_symbol("~") {
            StageKind::User
        } else if self.eat_symbol("%") {
            StageKind::Table
        } else {
            StageKind::Named
        };
        let name = if kind == StageKind::User {
            let tilde_end = self.tokens[self.pos - 1].end;
            if let Some(next) = self.peek()
                && next.start == tilde_end
                && !next.is_symbol("/")
                && !next.is_symbol(";")
            {
                return Err(syntax("invalid user stage"));
            }
            Name(Vec::new())
        } else {
            self.name()?
        };
        // Never let a comment delimiter truncate a key into a broader REMOVE prefix.
        let name_end = self.tokens[self.pos - 1].end;
        let mut path = String::new();
        if self.eat_symbol("/") {
            let start = self.tokens[self.pos - 1].end;
            let mut end = start;
            while let Some(t) = self.peek() {
                if t.start != end || t.is_symbol(";") {
                    break;
                }
                end = t.end;
                self.pos += 1;
            }
            let raw = &self.sql[start..end];
            if let Some(Kind::Str(s)) = self.tokens.get(self.pos - 1).map(|t| &t.kind)
                && raw.ends_with('\'')
            {
                let prefix = &self.sql[start..self.tokens[self.pos - 1].start];
                if !prefix.is_empty() && !prefix.ends_with('/') {
                    return Err(syntax("quote the entire file name"));
                }
                path = format!("{prefix}{s}");
            } else {
                path = raw.to_string();
            }
            if start != name_end + 1 || !safe_path(&path) {
                return Err(syntax("invalid stage path"));
            }
        }
        if self.sql[self.tokens[self.pos - 1].end..].starts_with(['/', '-']) {
            return Err(syntax("ambiguous stage path"));
        }

        Ok((name, kind, path))
    }
    fn file_format(&mut self, settings: &mut StorageOptions) -> Result<()> {
        if self.eat_symbol("(") {
            if self.eat_word("FORMAT_NAME") {
                self.expect_symbol("=")?;
                settings.format = Some(self.format_name()?);
            } else {
                while !self.peek_symbol(")") {
                    let k = self.ident()?;
                    self.expect_symbol("=")?;
                    self.format_option(k, &mut settings.options)?;
                    self.eat_symbol(",");
                }
                if !settings.options.contains_key("TYPE") {
                    return Err(syntax("inline format needs TYPE"));
                }
            }
            self.expect_symbol(")")?;
        } else {
            settings.format = Some(self.format_name()?)
        }
        Ok(())
    }
    fn copy_enum(&mut self, allowed: &[&str]) -> Result<String> {
        let v = if matches!(self.peek().map(|t| &t.kind), Some(Kind::Str(_))) {
            self.string()?.to_ascii_uppercase()
        } else {
            self.ident()?
        };
        if !allowed.contains(&v.as_str()) {
            return Err(syntax("invalid COPY option"));
        }
        Ok(v)
    }
    pub(super) fn copy_into(&mut self) -> Result<Command> {
        use shirokuma_contracts::command::CopySpec;
        self.expect_word("INTO")?;
        if self.peek_symbol("@") {
            return self.copy_export_after_into();
        }
        let target = self.name()?;
        let columns = if self.peek_symbol("(") {
            self.ident_list()?
        } else {
            vec![]
        };
        self.expect_word("FROM")?;
        let (stage, stage_kind, path) = self.stage_location()?;
        let mut files = Vec::new();
        let mut pattern = None;
        let mut settings = StorageOptions::default();
        let mut on_error = String::from("ABORT_STATEMENT");
        let mut match_by = String::from("NONE");
        let mut force = false;
        let mut seen = std::collections::BTreeSet::new();
        while !self.at_end() {
            let key = self.ident()?;
            if !seen.insert(key.clone()) {
                return Err(syntax("duplicate COPY option"));
            }
            self.expect_symbol("=")?;
            match key.as_str() {
                "FILES" => {
                    self.expect_symbol("(")?;
                    loop {
                        let file = self.string()?;
                        if file.is_empty()
                            || !safe_path(&file)
                            || files.contains(&file)
                            || files.len() >= 1000
                        {
                            return Err(syntax("invalid or duplicate COPY file"));
                        }
                        files.push(file);
                        if !self.eat_symbol(",") {
                            break;
                        }
                    }
                    self.expect_symbol(")")?;
                }
                "PATTERN" => pattern = Some(self.string()?),
                "FILE_FORMAT" => self.file_format(&mut settings)?,
                "ON_ERROR" => {
                    on_error = self.copy_enum(&["ABORT_STATEMENT", "CONTINUE", "SKIP_FILE"])?
                }
                "MATCH_BY_COLUMN_NAME" => {
                    match_by = self.copy_enum(&["NONE", "CASE_SENSITIVE", "CASE_INSENSITIVE"])?
                }
                "FORCE" => force = self.boolean()?,
                _ => return Err(syntax("unknown COPY option")),
            }
        }
        if !files.is_empty() && pattern.is_some() {
            return Err(syntax("choose FILES or PATTERN"));
        }
        if !columns.is_empty() && match_by != "NONE" {
            return Err(syntax("choose target columns or MATCH_BY_COLUMN_NAME"));
        }
        Ok(Command::CopyInto {
            spec: Box::new(CopySpec {
                target,
                columns,
                stage,
                stage_kind,
                path,
                files,
                pattern,
                format: settings.format,
                options: settings.options,
                on_error,
                match_by,
                force,
            }),
        })
    }

    /// `COPY INTO @stage/path FROM table | (SELECT ...) [FILE_FORMAT = ...]`.
    fn copy_export_after_into(&mut self) -> Result<Command> {
        use shirokuma_contracts::command::CopyExportSpec;
        let (stage, stage_kind, path) = self.stage_location()?;
        self.expect_word("FROM")?;
        let (from_table, query) = if self.peek_symbol("(") {
            self.expect_symbol("(")?;
            let start = self.tokens[self.pos - 1].end;
            let mut depth = 1usize;
            let mut end = start;
            while let Some(t) = self.peek() {
                if t.is_symbol("(") {
                    depth += 1;
                } else if t.is_symbol(")") {
                    depth -= 1;
                    if depth == 0 {
                        let end_pos = t.start;
                        let close = self.peek().cloned().unwrap_or(t.clone());
                        let _ = close;
                        end = end_pos;
                        self.pos += 1;
                        break;
                    }
                } else if t.is_symbol(";") {
                    break;
                }
                end = t.end;
                self.pos += 1;
            }
            if depth != 0 {
                return Err(syntax("unterminated query in COPY INTO @stage"));
            }
            let text = self.sql[start..end].trim().to_string();
            if text.is_empty() {
                return Err(syntax("COPY INTO @stage needs a query"));
            }
            query::check_query(&text)?;
            (None, Some(text))
        } else {
            (Some(self.name()?), None)
        };
        let mut settings = StorageOptions::default();
        while !self.at_end() {
            let key = self.ident()?;
            self.expect_symbol("=")?;
            match key.as_str() {
                "FILE_FORMAT" => self.file_format(&mut settings)?,
                _ => {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        format!("COPY INTO @stage option {key} is not supported."),
                    ));
                }
            }
        }
        Ok(Command::CopyExport {
            spec: Box::new(CopyExportSpec {
                stage,
                stage_kind,
                path,
                from_table,
                query,
                format: settings.format,
                options: settings.options,
            }),
        })
    }
}
