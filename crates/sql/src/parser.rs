//! 管理系の文の手書きパーサ（仕様書 §9「手書き」、文法は docs/spec/sql-grammar.md）。
//!
//! 文から `contracts` の [`Command`] を直接作る。式やSELECTの本体は原文を切り出し、
//! sqlparserで構文を確かめてから持たせる。段階0で実行しない文（段階1A以降）は
//! `FEATURE_NOT_SUPPORTED` を返す。

mod routine;
use shirokuma_contracts::command::{
    AddOrDrop, ColumnAlteration, ColumnDef, ColumnMasking, Command, Container, ContainerChange,
    CreateMode, CurrentGrants, GrantOn, Grantee, KeyKind, Name, ObjectType, ParamChange,
    ParamLiteral, ParamScope, PolicyArg, PolicyType, Privileges, RelationChange,
    ResourceMonitorAction as CmdMonitorAction, ResourceMonitorTrigger as CmdMonitorTrigger,
    SecondaryRoles, ShowGrants, ShowIn, ShowKind, ShowPage, StageKind, TableKey, TagValue,
    TaskAction, UserChange, UserSetting, WarehouseChange, WarehouseOptions,
};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::resource::{
    ResourceMonitorAction as CoreMonitorAction, ResourceMonitorDetail,
    ResourceMonitorTrigger as CoreMonitorTrigger,
};
use shirokuma_core::vector::{VECTOR_ELEMENT_TYPE, VectorType};

use crate::lexer::{Kind, Token, tokenize};
use crate::query;

/// 手書きパーサで扱う文の先頭の語。
pub const ADMIN_KEYWORDS: &[&str] = &[
    "USE", "CREATE", "ALTER", "DROP", "UNDROP", "GRANT", "REVOKE", "SHOW", "DESCRIBE", "DESC",
    "TRUNCATE", "BEGIN", "START", "COMMIT", "ROLLBACK", "COPY", "LIST", "LS", "REMOVE", "RM",
    "PUT", "GET", "EXECUTE", "WRITE", "AUDIT", "PUBLISH", "DISCARD",
];

fn syntax(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::SyntaxError, message)
}

fn unsupported(what: &str, stage: &str) -> Error {
    Error::new(
        ErrorCode::FeatureNotSupported,
        format!("{what} is not supported yet (planned for stage {stage})."),
    )
}

/// 管理系の文を1つパースする。
pub fn parse_command(sql: &str) -> Result<Command> {
    parse_command_version(sql, true)
}

pub(crate) fn parse_command_version(sql: &str, ddl_v2: bool) -> Result<Command> {
    let tokens = tokenize(sql)?;
    if tokens
        .first()
        .is_some_and(|t| t.is_word("SHIROKUMA_MAINTAIN"))
    {
        return Err(syntax("syntax error at position 1: expected statement"));
    }
    let mut p = Parser {
        sql,
        tokens,
        ddl_v2,
        pos: 0,
    };
    let cmd = p.statement()?;
    p.finish()?;
    Ok(cmd)
}

pub fn parse_ctas(sql: &str) -> Result<(CreateMode, Name, String)> {
    let mut p = Parser {
        sql,
        tokens: tokenize(sql)?,
        ddl_v2: true,
        pos: 0,
    };
    p.expect_word("CREATE")?;
    let replace = p.or_replace();
    p.expect_word("TABLE")?;
    let mode = p.create_mode(replace)?;
    let name = p.name()?;
    p.expect_word("AS")?;
    let select = p.rest_from(p.pos)?;
    query::check_query(&select)?;
    p.finish()?;
    Ok((mode, name, select))
}

mod stage;

struct Parser<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    ddl_v2: bool,
    pos: usize,
}

/// 種類の語（単数形と複数形）。
const KINDS: &[(&[&str], &[&str], ObjectType)] = &[
    (&["WAREHOUSE"], &["WAREHOUSES"], ObjectType::Warehouse),
    (&["DATABASE"], &["DATABASES"], ObjectType::Database),
    (&["SCHEMA"], &["SCHEMAS"], ObjectType::Schema),
    (&["TABLE"], &["TABLES"], ObjectType::Table),
    (&["VIEW"], &["VIEWS"], ObjectType::View),
    (&["ROLE"], &["ROLES"], ObjectType::Role),
    (&["USER"], &["USERS"], ObjectType::User),
    (
        &["MASKING", "POLICY"],
        &["MASKING", "POLICIES"],
        ObjectType::MaskingPolicy,
    ),
    (
        &["ROW", "ACCESS", "POLICY"],
        &["ROW", "ACCESS", "POLICIES"],
        ObjectType::RowAccessPolicy,
    ),
    (&["STAGE"], &["STAGES"], ObjectType::Stage),
    (
        &["FILE", "FORMAT"],
        &["FILE", "FORMATS"],
        ObjectType::FileFormat,
    ),
    (&["SEQUENCE"], &["SEQUENCES"], ObjectType::Sequence),
    (&["FUNCTION"], &["FUNCTIONS"], ObjectType::Function),
    (&["TAG"], &["TAGS"], ObjectType::Tag),
    (&["STREAM"], &["STREAMS"], ObjectType::Stream),
    (&["TASK"], &["TASKS"], ObjectType::Task),
    (&["PIPE"], &["PIPES"], ObjectType::Pipe),
    (
        &["STORAGE", "INTEGRATION"],
        &["STORAGE", "INTEGRATIONS"],
        ObjectType::StorageIntegration,
    ),
    (
        &["INTEGRATION"],
        &["INTEGRATIONS"],
        ObjectType::StorageIntegration,
    ),
    (
        &["RESOURCE", "MONITOR"],
        &["RESOURCE", "MONITORS"],
        ObjectType::ResourceMonitor,
    ),
];

impl<'a> Parser<'a> {
    // ---- 基本の操作 ----

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn peek_word(&self, kw: &str) -> bool {
        self.peek().is_some_and(|t| t.is_word(kw))
    }

    fn peek_words(&self, kws: &[&str]) -> bool {
        kws.iter()
            .enumerate()
            .all(|(i, kw)| self.peek_at(i).is_some_and(|t| t.is_word(kw)))
    }

    fn eat_word(&mut self, kw: &str) -> bool {
        if self.peek_word(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_words(&mut self, kws: &[&str]) -> bool {
        if self.peek_words(kws) {
            self.pos += kws.len();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, kw: &str) -> Result<()> {
        if self.eat_word(kw) {
            Ok(())
        } else {
            Err(self.unexpected(kw))
        }
    }

    fn expect_words(&mut self, kws: &[&str]) -> Result<()> {
        for kw in kws {
            self.expect_word(kw)?;
        }
        Ok(())
    }

    fn peek_symbol(&self, s: &str) -> bool {
        self.peek().is_some_and(|t| t.is_symbol(s))
    }

    fn eat_symbol(&mut self, s: &str) -> bool {
        if self.peek_symbol(s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_symbol(&mut self, s: &str) -> Result<()> {
        if self.eat_symbol(s) {
            Ok(())
        } else {
            Err(self.unexpected(s))
        }
    }

    fn unexpected(&self, expected: &str) -> Error {
        if self.tokens.iter().any(|t| t.is_word("CREDENTIALS")) {
            return syntax("invalid stage statement");
        }
        match self.peek() {
            Some(t) => syntax(format!(
                "syntax error at position {}: expected {expected}, found '{}'",
                t.start + 1,
                &self.sql[t.start..t.end]
            )),
            None => syntax(format!(
                "syntax error: expected {expected}, found end of statement"
            )),
        }
    }

    /// 文の終わり（末尾の `;` は1つまで）。
    fn finish(&mut self) -> Result<()> {
        self.eat_symbol(";");
        if self.peek().is_some() {
            return Err(self.unexpected("end of statement"));
        }
        Ok(())
    }

    fn at_end(&self) -> bool {
        match self.peek() {
            None => true,
            Some(t) => t.is_symbol(";") && self.peek_at(1).is_none(),
        }
    }

    /// 識別子（正規化済み）。
    fn ident(&mut self) -> Result<String> {
        let t = self
            .peek()
            .cloned()
            .ok_or_else(|| self.unexpected("identifier"))?;
        let v = match &t.kind {
            Kind::Word(w) => Ident::unquoted(w)?.as_str().to_string(),
            Kind::Quoted(q) => Ident::quoted(q, false)?.as_str().to_string(),
            _ => return Err(self.unexpected("identifier")),
        };
        self.pos += 1;
        Ok(v)
    }

    /// 1〜3個の部分の名前。
    fn name(&mut self) -> Result<Name> {
        let mut parts = vec![self.ident()?];
        while self.peek_symbol(".") {
            self.pos += 1;
            parts.push(self.ident()?);
        }
        if parts.len() > 3 {
            return Err(syntax("a name has one to three parts"));
        }
        Ok(Name(parts))
    }

    /// アカウント直下のオブジェクトの名前（1個の部分）。
    fn simple_name(&mut self) -> Result<String> {
        let n = self.name()?;
        if n.0.len() != 1 {
            return Err(syntax(format!("'{}' must be a simple name", n.0.join("."))));
        }
        Ok(n.0.into_iter().next().unwrap_or_default())
    }

    fn string(&mut self) -> Result<String> {
        match self.peek().map(|t| t.kind.clone()) {
            Some(Kind::Str(s)) => {
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.unexpected("string literal")),
        }
    }

    fn integer(&mut self) -> Result<i64> {
        match self.peek().map(|t| t.kind.clone()) {
            Some(Kind::Number(n)) => {
                self.pos += 1;
                n.parse::<i64>()
                    .map_err(|_| syntax(format!("'{n}' is not an integer")))
            }
            _ => Err(self.unexpected("integer")),
        }
    }

    fn signed_integer(&mut self) -> Result<i64> {
        if !self.eat_symbol("-") {
            return self.integer();
        }
        let Some(Kind::Number(n)) = self.peek().map(|t| &t.kind) else {
            return Err(self.unexpected("integer"));
        };
        let signed = format!("-{n}")
            .parse::<i64>()
            .map_err(|_| syntax("Invalid signed integer"))?;
        self.pos += 1;
        Ok(signed)
    }

    /// `LIMIT n` の行数（1〜10000。Snowflakeの `SHOW` の上限）。
    fn show_limit(&mut self) -> Result<u32> {
        let n = self.integer()?;
        if !(1..=10_000).contains(&n) {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!("LIMIT must be between 1 and 10000, but was {n}."),
            ));
        }
        Ok(n as u32)
    }

    fn boolean(&mut self) -> Result<bool> {
        if self.eat_word("TRUE") {
            Ok(true)
        } else if self.eat_word("FALSE") {
            Ok(false)
        } else {
            Err(self.unexpected("TRUE or FALSE"))
        }
    }

    /// `= value` の `=`（Snowflakeでは省略できる箇所がある）。
    fn equals(&mut self) {
        self.eat_symbol("=");
    }

    /// `COMMENT = 'text'`。
    fn comment_clause(&mut self) -> Result<Option<String>> {
        if self.eat_word("COMMENT") {
            self.equals();
            Ok(Some(self.string()?))
        } else {
            Ok(None)
        }
    }

    /// 単数形の種類の語。
    fn kind(&mut self) -> Option<ObjectType> {
        for (singular, _, kind) in KINDS {
            if self.eat_words(singular) {
                return Some(*kind);
            }
        }
        None
    }

    /// 複数形の種類の語。
    fn kind_plural(&mut self) -> Option<ObjectType> {
        for (_, plural, kind) in KINDS {
            if self.eat_words(plural) {
                return Some(*kind);
            }
        }
        None
    }

    fn expect_kind(&mut self) -> Result<ObjectType> {
        self.kind().ok_or_else(|| self.unexpected("object type"))
    }

    /// 原文の `from` 番目のトークンから文の終わり（末尾の `;` を除く）まで。
    fn rest_from(&mut self, from: usize) -> Result<String> {
        let mut end = self.tokens.len();
        if end > from && self.tokens[end - 1].is_symbol(";") {
            end -= 1;
        }
        if end <= from {
            return Err(syntax("syntax error: unexpected end of statement"));
        }
        let text = self.sql[self.tokens[from].start..self.tokens[end - 1].end].to_string();
        self.pos = end;
        Ok(text)
    }

    /// `CREATE` の後の `OR REPLACE`。
    fn or_replace(&mut self) -> bool {
        self.eat_words(&["OR", "REPLACE"])
    }

    /// 種類の語の後の `IF NOT EXISTS` と、`OR REPLACE` を合わせた作成の方法。
    fn create_mode(&mut self, or_replace: bool) -> Result<CreateMode> {
        let if_not_exists = self.eat_words(&["IF", "NOT", "EXISTS"]);
        match (or_replace, if_not_exists) {
            (true, true) => Err(syntax(
                "OR REPLACE and IF NOT EXISTS cannot be used together",
            )),
            (true, false) => Ok(CreateMode::OrReplace),
            (false, true) => Ok(CreateMode::IfNotExists),
            (false, false) => Ok(CreateMode::Create),
        }
    }

    // ---- 文 ----

    fn statement(&mut self) -> Result<Command> {
        let Some(first) = self.peek().cloned() else {
            return Err(syntax("empty statement"));
        };
        let Kind::Word(w) = &first.kind else {
            return Err(self.unexpected("statement"));
        };
        self.pos += 1;
        match w.to_ascii_uppercase().as_str() {
            "USE" => self.use_stmt(),
            "CREATE" => self.create(),
            "ALTER" => self.alter(),
            "DROP" => self.drop_stmt(),
            "UNDROP" => {
                let object_type = self.expect_kind()?;
                if !matches!(
                    object_type,
                    ObjectType::Database | ObjectType::Schema | ObjectType::Table
                ) {
                    return Err(unsupported("UNDROP for this object", "future"));
                }
                Ok(Command::Undrop {
                    object_type,
                    name: self.name()?,
                })
            }
            "GRANT" => self.grant(),
            "REVOKE" => self.revoke(),
            "SHOW" => self.show(),
            "DESCRIBE" | "DESC" => self.describe(),
            "TRUNCATE" => self.truncate(),
            "BEGIN" => {
                // BEGIN [TRANSACTION | WORK] [NAME n]
                let _ = self.eat_word("TRANSACTION") || self.eat_word("WORK");
                if self.eat_word("NAME") {
                    self.ident()?;
                }
                Ok(Command::Begin)
            }
            "START" => {
                self.expect_word("TRANSACTION")?;
                if self.eat_word("NAME") {
                    self.ident()?;
                }
                Ok(Command::Begin)
            }
            "COMMIT" => {
                self.eat_word("WORK");
                Ok(Command::Commit)
            }
            "ROLLBACK" => {
                self.eat_word("WORK");
                Ok(Command::Rollback)
            }
            "COPY" => self.copy_into(),
            "EXECUTE" => {
                self.expect_word("TASK")?;
                Ok(Command::ExecuteTask { name: self.name()? })
            }
            "LIST" | "LS" | "REMOVE" | "RM" | "PUT" | "GET" => {
                self.stage_files(&w.to_ascii_uppercase())
            }
            "WRITE" => self.wap_write(),
            "AUDIT" => self.wap_audit(),
            "PUBLISH" => self.wap_publish_or_discard(true),
            "DISCARD" => self.wap_publish_or_discard(false),
            _ => Err(self.unexpected("statement")),
        }
    }

    fn use_stmt(&mut self) -> Result<Command> {
        if self.eat_word("ROLE") {
            return Ok(Command::UseRole {
                name: self.simple_name()?,
            });
        }
        if self.eat_words(&["SECONDARY", "ROLES"]) {
            let roles = if self.eat_word("ALL") {
                SecondaryRoles::All
            } else if self.eat_word("NONE") {
                SecondaryRoles::None
            } else {
                let mut names = vec![self.simple_name()?];
                while self.eat_symbol(",") {
                    names.push(self.simple_name()?);
                }
                SecondaryRoles::Roles(names)
            };
            return Ok(Command::UseSecondaryRoles { roles });
        }
        if self.eat_word("WAREHOUSE") {
            return Ok(Command::UseWarehouse {
                name: self.simple_name()?,
            });
        }
        if self.eat_word("SCHEMA") {
            let name = self.name()?;
            if name.0.len() > 2 {
                return Err(syntax("a schema name has one or two parts"));
            }
            return Ok(Command::UseSchema { name });
        }
        // USE [DATABASE] d、USE d.s（スキーマ）
        let explicit_db = self.eat_word("DATABASE");
        let name = self.name()?;
        match (explicit_db, name.0.len()) {
            (_, 1) => Ok(Command::UseDatabase {
                name: name.0.into_iter().next().unwrap_or_default(),
            }),
            (false, 2) => Ok(Command::UseSchema { name }),
            _ => Err(syntax("invalid name in USE")),
        }
    }

    fn create(&mut self) -> Result<Command> {
        let or_replace = self.or_replace();
        let secure = self.eat_word("SECURE");
        if self.eat_words(&["TEMPORARY"]) || self.eat_words(&["TEMP"]) || self.eat_word("TRANSIENT")
        {
            return Err(unsupported("TEMPORARY and TRANSIENT objects", "2"));
        }
        if self.eat_word("VIEW") {
            return self.create_view(or_replace, secure);
        }
        if self.eat_word("FUNCTION") {
            return self.function(or_replace, secure);
        }
        if secure {
            return Err(self.unexpected("VIEW"));
        }
        if self.eat_words(&["MATERIALIZED", "VIEW"]) {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Materialized views are not supported.",
            ));
        }
        if self.peek_words(&["AI", "MODEL"]) {
            self.pos += 2;
            if or_replace {
                return Err(syntax("OR REPLACE is not supported for CREATE AI MODEL"));
            }
            return self.create_ai_model();
        }
        if self.peek_words(&["ML", "MODEL"]) {
            self.pos += 2;
            if or_replace {
                return Err(syntax("OR REPLACE is not supported for CREATE ML MODEL"));
            }
            return self.create_ml_model();
        }
        let Some(kind) = self.kind() else {
            return Err(self.unexpected("object type"));
        };
        match kind {
            ObjectType::Role => {
                let mode = self.create_mode(or_replace)?;
                let name = self.simple_name()?;
                let comment = self.comment_clause()?;
                Ok(Command::CreateRole {
                    mode,
                    name,
                    comment,
                })
            }
            ObjectType::Warehouse => {
                let mode = self.create_mode(or_replace)?;
                let name = self.simple_name()?;
                let options = self.warehouse_options()?;
                Ok(Command::CreateWarehouse {
                    mode,
                    name,
                    options,
                })
            }
            ObjectType::Database => {
                let mode = self.create_mode(or_replace)?;
                let name = self.simple_name()?;
                if self.peek_word("CLONE") {
                    return self.clone_stmt(ObjectType::Database, mode, Name::simple(name));
                }
                let (retention, comment) = self.retention_and_comment()?;
                Ok(Command::CreateDatabase {
                    mode,
                    name,
                    data_retention_time_in_days: retention,
                    comment,
                })
            }
            ObjectType::Schema => {
                let mode = self.create_mode(or_replace)?;
                let name = self.name()?;
                if name.0.len() > 2 {
                    return Err(syntax("a schema name has one or two parts"));
                }
                if self.peek_word("CLONE") {
                    return self.clone_stmt(ObjectType::Schema, mode, name);
                }
                let managed_access = self.eat_words(&["WITH", "MANAGED", "ACCESS"]);
                let (retention, comment) = self.retention_and_comment()?;
                Ok(Command::CreateSchema {
                    mode,
                    name,
                    managed_access,
                    data_retention_time_in_days: retention,
                    comment,
                })
            }
            ObjectType::Table => self.create_table(or_replace),
            ObjectType::Stream => self.create_stream(or_replace),
            ObjectType::Task => self.create_task(or_replace),
            ObjectType::MaskingPolicy => self.create_policy(PolicyType::Masking, or_replace),
            ObjectType::RowAccessPolicy => self.create_policy(PolicyType::RowAccess, or_replace),
            ObjectType::User => {
                let mode = self.create_mode(or_replace)?;
                let name = self.simple_name()?;
                let mut settings = Vec::new();
                while !self.at_end() && !self.peek_word("FROM") {
                    let key = self.param_name()?;
                    self.expect_symbol("=")?;
                    if key.as_str() == "EXTERNAL_ID" {
                        settings.push(self.external_id()?);
                    } else {
                        settings.push(self.user_setting(&key, true)?);
                    }
                    self.eat_symbol(",");
                }
                if !self.eat_words(&["FROM", "REGISTRATION"]) {
                    // 外部IDを直接与える作成（値の分かっている人。仕様書 §4.1）。外部IDは必須。
                    if !settings
                        .iter()
                        .any(|s| matches!(s, UserSetting::ExternalId { .. }))
                    {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "CREATE USER needs EXTERNAL_ID = (ISSUER = '...' SUBJECT = '...') or FROM REGISTRATION '<registration ID>'.",
                        ));
                    }
                    return Ok(Command::CreateUser {
                        mode,
                        name,
                        settings,
                    });
                }
                if mode != CreateMode::Create {
                    return Err(syntax(
                        "OR REPLACE and IF NOT EXISTS cannot be used with FROM REGISTRATION",
                    ));
                }
                if settings
                    .iter()
                    .any(|s| matches!(s, UserSetting::ExternalId { .. }))
                {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "FROM REGISTRATION takes the external ID from the registration; do not give EXTERNAL_ID.",
                    ));
                }
                let registration = self.string()?;
                Ok(Command::CreateUserFromRegistration {
                    name,
                    settings,
                    registration,
                })
            }
            ObjectType::Stage | ObjectType::FileFormat => {
                let mode = self.create_mode(or_replace)?;
                self.storage(kind, Some(mode))
            }
            ObjectType::Sequence => {
                let mode = self.create_mode(or_replace)?;
                self.sequence(Some(mode))
            }
            ObjectType::Function => Err(self.unexpected("FUNCTION")),
            ObjectType::ResourceMonitor => self.create_resource_monitor(or_replace),
            ObjectType::StorageIntegration => self.create_storage_integration(or_replace),
            ObjectType::Pipe => self.create_pipe(or_replace),
            ObjectType::Tag => {
                let mode = self.create_mode(or_replace)?;
                let name = self.name()?;
                let comment = self.comment_clause()?;
                Ok(Command::CreateTag {
                    mode,
                    name,
                    comment,
                })
            }
            ObjectType::View => Err(self.unexpected("object type")),
            ObjectType::AiModel => Err(self.unexpected("MODEL_NAME")),
            ObjectType::MlModel => Err(self.unexpected("ML MODEL")),
        }
    }

    /// `CREATE AI MODEL <name> MODEL_NAME = '<adapter-model>' PURPOSES = (<purpose> [, ...])
    /// [ DIMENSION = <n> ]`（仕様書 §9.14.1）。
    fn create_ai_model(&mut self) -> Result<Command> {
        let name = Name::simple(self.simple_name()?);
        self.expect_word("MODEL_NAME")?;
        self.equals();
        let model_name = self.string()?;
        self.expect_word("PURPOSES")?;
        self.equals();
        let raw_purposes = self.ident_list()?;
        let mut purposes = Vec::with_capacity(raw_purposes.len());
        for raw in &raw_purposes {
            let purpose = shirokuma_core::ai::AiPurpose::from_name(raw).ok_or_else(|| {
                Error::new(
                    ErrorCode::InvalidParameterValue,
                    format!("Unknown AI model purpose {raw}."),
                )
            })?;
            purposes.push(purpose);
        }
        let dimension = if self.eat_word("DIMENSION") {
            self.equals();
            let n = self.integer()?;
            Some(u32::try_from(n).map_err(|_| {
                Error::new(
                    ErrorCode::InvalidParameterValue,
                    "AI model DIMENSION is out of range.",
                )
            })?)
        } else {
            None
        };
        let detail = shirokuma_core::ai::AiModelDetail::new(model_name, purposes, dimension)?;
        self.finish()?;
        Ok(Command::CreateAiModel {
            name,
            model_name: detail.model_name,
            purposes: detail
                .purposes
                .iter()
                .map(|purpose| purpose.name().to_string())
                .collect(),
            dimension: detail.dimension,
        })
    }

    /// `CREATE ML MODEL <db.schema.name> TYPE = <kind> [SEASON_LENGTH = <n>] AS <select>`
    /// （仕様書 §9.14.1、ml-timeseries.md）。
    fn create_ml_model(&mut self) -> Result<Command> {
        let name = self.name()?;
        self.expect_word("TYPE")?;
        self.equals();
        let raw_kind = self.ident()?;
        let kind = match raw_kind.to_ascii_uppercase().as_str() {
            "FORECAST" => "FORECAST",
            "ANOMALY_DETECTION" => "ANOMALY_DETECTION",
            "CLASSIFICATION" => "CLASSIFICATION",
            _ => {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    format!("Unknown ML model type {raw_kind}."),
                ));
            }
        };
        let classification = kind == "CLASSIFICATION";
        let season_length = if self.eat_word("SEASON_LENGTH") {
            if classification {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "SEASON_LENGTH is not supported for CLASSIFICATION.",
                ));
            }
            self.equals();
            let n = self.integer()?;
            if !(2..=64).contains(&n) {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "ML SEASON_LENGTH must be between 2 and 64.",
                ));
            }
            Some(n as u16)
        } else {
            None
        };
        self.expect_word("AS")?;
        let start = self.pos;
        if self.tokens[start..]
            .iter()
            .enumerate()
            .any(|(i, t)| t.is_symbol(";") && start + i + 1 != self.tokens.len())
        {
            return Err(syntax(
                "multiple statements are not supported in one request",
            ));
        }
        let select = self.rest_from(start)?;
        query::check_query(&select)?;
        if classification {
            crate::ml::classification_training_select(&select)?;
        } else {
            crate::ml::training_select(&select)?;
        }
        self.finish()?;
        Ok(Command::CreateMlModel {
            name,
            kind: kind.to_string(),
            season_length,
            definition: select,
        })
    }

    /// `WRITE WAP <候補名> AS INSERT INTO <表> ... VALUES (...)`（仕様書 §9.13.4）。
    fn wap_write(&mut self) -> Result<Command> {
        self.expect_word("WAP")?;
        let name = self.ident()?;
        self.expect_word("AS")?;
        let start = self.pos;
        let sql = self.rest_from(start)?;
        let stmt = query::parse_statement(&sql)?;
        let sqlparser::ast::Statement::Insert(insert) = &stmt else {
            return Err(syntax(
                "WRITE WAP requires a single INSERT ... VALUES statement",
            ));
        };
        if !insert.into
            || insert.overwrite
            || insert.replace_into
            || insert.on.is_some()
            || insert.multi_table_insert_type.is_some()
            || !insert
                .source
                .as_ref()
                .is_some_and(|q| matches!(q.body.as_ref(), sqlparser::ast::SetExpr::Values(_)))
        {
            return Err(syntax("WRITE WAP requires INSERT INTO ... VALUES (...)"));
        }
        let sqlparser::ast::TableObject::TableName(table_name) = &insert.table else {
            return Err(syntax("WRITE WAP target must be a table name"));
        };
        let parts = crate::classify::normalize_name(table_name)
            .ok_or_else(|| syntax("invalid table name in WRITE WAP"))?;
        if parts.is_empty() || parts.len() > 3 {
            return Err(syntax("a table name has one to three parts"));
        }
        Ok(Command::WapWrite {
            name,
            table: Name(parts),
            sql,
        })
    }

    fn wap_audit(&mut self) -> Result<Command> {
        self.expect_word("WAP")?;
        let name = self.ident()?;
        self.expect_word("ON")?;
        let table = self.name()?;
        self.expect_word("EXPECT")?;
        self.expect_word("ROWS")?;
        self.expect_symbol("=")?;
        if self.eat_symbol("-") {
            let _ = self.integer()?;
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "AUDIT WAP EXPECT ROWS must be a non-negative integer.",
            ));
        }
        let expected = self.integer()?;
        if expected < 0 {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "AUDIT WAP EXPECT ROWS must be a non-negative integer.",
            ));
        }
        Ok(Command::WapAudit {
            name,
            table,
            expected_rows: expected as u64,
        })
    }

    fn wap_publish_or_discard(&mut self, publish: bool) -> Result<Command> {
        self.expect_word("WAP")?;
        let name = self.ident()?;
        self.expect_word("ON")?;
        let table = self.name()?;
        Ok(if publish {
            Command::WapPublish { name, table }
        } else {
            Command::WapDiscard { name, table }
        })
    }

    /// `CREATE [OR REPLACE] STREAM [IF NOT EXISTS] s ON TABLE t [APPEND_ONLY = TRUE|FALSE] [COMMENT = '...']`。
    fn create_stream(&mut self, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.name()?;
        self.expect_word("ON")?;
        self.expect_word("TABLE")?;
        let source = self.name()?;
        let mut append_only = false;
        let mut comment = None;
        loop {
            if self.eat_word("APPEND_ONLY") {
                self.equals();
                append_only = self.boolean()?;
            } else if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else {
                break;
            }
        }
        Ok(Command::CreateStream {
            mode,
            name,
            source,
            append_only,
            comment,
        })
    }

    /// `CREATE [OR REPLACE] TASK [IF NOT EXISTS] t WAREHOUSE = w [SCHEDULE = 'n MINUTE[S]' | AFTER p]
    /// [WHEN SYSTEM$STREAM_HAS_DATA('s')] [COMMENT = '...'] AS <DML>`。
    fn create_task(&mut self, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.name()?;
        let mut warehouse = None;
        let mut schedule_minutes = None;
        let mut after = None;
        let mut when_stream = None;
        let mut comment = None;
        loop {
            if self.eat_word("WAREHOUSE") {
                self.equals();
                if warehouse.is_some() {
                    return Err(syntax("WAREHOUSE is given twice in CREATE TASK"));
                }
                warehouse = Some(self.name()?);
            } else if self.eat_word("SCHEDULE") {
                self.equals();
                if schedule_minutes.is_some() {
                    return Err(syntax("SCHEDULE is given twice in CREATE TASK"));
                }
                let raw = self.string()?;
                schedule_minutes = Some(parse_task_schedule(&raw)?);
            } else if self.eat_word("AFTER") {
                if after.is_some() {
                    return Err(syntax("AFTER is given twice in CREATE TASK"));
                }
                after = Some(self.name()?);
            } else if self.eat_word("WHEN") {
                if when_stream.is_some() {
                    return Err(syntax("WHEN is given twice in CREATE TASK"));
                }
                let function = self.ident()?;
                if !function.eq_ignore_ascii_case("SYSTEM$STREAM_HAS_DATA") {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Task WHEN supports only SYSTEM$STREAM_HAS_DATA('stream').",
                    ));
                }
                self.expect_symbol("(")?;
                let raw = self.string()?;
                self.expect_symbol(")")?;
                let parsed = ObjectName::parse(&raw, false)?;
                when_stream = Some(Name(
                    parsed
                        .parts()
                        .iter()
                        .map(|p| p.as_str().to_string())
                        .collect(),
                ));
            } else if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else {
                break;
            }
        }
        let Some(warehouse) = warehouse else {
            return Err(syntax("CREATE TASK requires WAREHOUSE = <warehouse>."));
        };
        if schedule_minutes.is_some() && after.is_some() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "A task cannot have both SCHEDULE and AFTER.",
            ));
        }
        self.expect_word("AS")?;
        let start = self.pos;
        let body = self.rest_from(start)?;
        validate_task_body(&body)?;
        Ok(Command::CreateTask {
            mode,
            name,
            warehouse,
            schedule_minutes,
            after,
            when_stream,
            body,
            comment,
        })
    }

    /// `CREATE [OR REPLACE] STORAGE INTEGRATION [IF NOT EXISTS] i
    /// TYPE = EXTERNAL_STAGE STORAGE_PROVIDER = 'S3' [ENABLED = TRUE|FALSE]
    /// STORAGE_ALLOWED_LOCATIONS = ('s3://.../' [, ...]) [COMMENT = '...']`.
    fn create_storage_integration(&mut self, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.simple_name()?;
        let mut kind = None;
        let mut provider = None;
        let mut enabled = false;
        let mut locations = None;
        let mut comment = None;
        while !self.at_end() {
            if self.eat_word("TYPE") {
                self.equals();
                let value = self.ident()?.to_ascii_uppercase();
                if value != "EXTERNAL_STAGE" {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "Storage integration TYPE must be EXTERNAL_STAGE.",
                    ));
                }
                kind = Some(value);
            } else if self.eat_word("STORAGE_PROVIDER") {
                self.equals();
                let value = if matches!(self.peek().map(|t| &t.kind), Some(Kind::Str(_))) {
                    self.string()?
                } else {
                    self.ident()?
                }
                .to_ascii_uppercase();
                if value != "S3" {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Only the S3 storage provider is supported.",
                    ));
                }
                provider = Some(value);
            } else if self.eat_word("ENABLED") {
                self.equals();
                enabled = self.boolean()?;
            } else if self.eat_words(&["STORAGE_ALLOWED_LOCATIONS"]) {
                self.equals();
                self.expect_symbol("(")?;
                let mut values = Vec::new();
                if self.eat_symbol(")") {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "STORAGE_ALLOWED_LOCATIONS cannot be empty.",
                    ));
                }
                loop {
                    let value = self.string()?;
                    crate::stage::parse_s3_location(&value)?;
                    values.push(value);
                    if !self.eat_symbol(",") {
                        break;
                    }
                }
                self.expect_symbol(")")?;
                locations = Some(values);
            } else if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else {
                break;
            }
        }
        if kind.is_none() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "CREATE STORAGE INTEGRATION requires TYPE = EXTERNAL_STAGE.",
            ));
        }
        let provider = provider.ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "CREATE STORAGE INTEGRATION requires STORAGE_PROVIDER = 'S3'.",
            )
        })?;
        let allowed_locations = locations.ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "CREATE STORAGE INTEGRATION requires STORAGE_ALLOWED_LOCATIONS.",
            )
        })?;
        Ok(Command::CreateStorageIntegration {
            mode,
            name,
            provider,
            enabled,
            allowed_locations,
            comment,
        })
    }

    /// `ALTER STORAGE INTEGRATION [IF EXISTS] i SET ENABLED = TRUE|FALSE
    /// [STORAGE_ALLOWED_LOCATIONS = ('s3://.../' [, ...])] [COMMENT = '...']`.
    fn alter_storage_integration(&mut self) -> Result<Command> {
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.simple_name()?;
        self.expect_word("SET")?;
        let mut enabled = None;
        let mut comment = None;
        let mut allowed_locations = None;
        loop {
            if self.eat_word("ENABLED") {
                self.equals();
                enabled = Some(self.boolean()?);
            } else if self.eat_words(&["STORAGE_ALLOWED_LOCATIONS"]) {
                self.equals();
                self.expect_symbol("(")?;
                let mut values = Vec::new();
                if self.eat_symbol(")") {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "STORAGE_ALLOWED_LOCATIONS cannot be empty.",
                    ));
                }
                loop {
                    let value = self.string()?;
                    crate::stage::parse_s3_location(&value)?;
                    values.push(value);
                    if !self.eat_symbol(",") {
                        break;
                    }
                }
                self.expect_symbol(")")?;
                allowed_locations = Some(values);
            } else if self.peek_word("COMMENT") {
                comment = Some(self.comment_clause()?);
            } else {
                break;
            }
            self.eat_symbol(",");
            if self.at_end() {
                break;
            }
            if !self.peek_word("ENABLED")
                && !self.peek_word("COMMENT")
                && !self.peek_words(&["STORAGE_ALLOWED_LOCATIONS"])
            {
                return Err(self.unexpected("ENABLED, STORAGE_ALLOWED_LOCATIONS or COMMENT"));
            }
        }
        if enabled.is_none() && comment.is_none() && allowed_locations.is_none() {
            return Err(self.unexpected("ENABLED"));
        }
        Ok(Command::AlterStorageIntegration {
            if_exists,
            name,
            enabled,
            comment,
            allowed_locations,
        })
    }

    /// `CREATE [OR REPLACE] PIPE [IF NOT EXISTS] p [AUTO_INGEST = TRUE] AS COPY INTO ...`.
    fn create_pipe(&mut self, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.name()?;
        let mut auto_ingest = false;
        let mut comment = None;
        loop {
            if self.eat_word("AUTO_INGEST") {
                self.equals();
                auto_ingest = self.boolean()?;
            } else if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else {
                break;
            }
        }
        self.expect_word("AS")?;
        let start = self.pos;
        let body = self.rest_from(start)?;
        validate_pipe_body(&body)?;
        Ok(Command::CreatePipe {
            mode,
            name,
            auto_ingest,
            body,
            comment,
        })
    }

    /// `ALTER PIPE [IF EXISTS] p SET PIPE_EXECUTION_PAUSED = TRUE|FALSE`.
    fn alter_pipe(&mut self) -> Result<Command> {
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.name()?;
        self.expect_word("SET")?;
        self.expect_words(&["PIPE_EXECUTION_PAUSED"])?;
        self.equals();
        let paused = self.boolean()?;
        Ok(Command::AlterPipe {
            if_exists,
            name,
            paused,
        })
    }

    /// `ALTER TASK [IF EXISTS] t RESUME | SUSPEND`。
    fn alter_task(&mut self) -> Result<Command> {
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.name()?;
        let action = if self.eat_word("RESUME") {
            TaskAction::Resume
        } else if self.eat_word("SUSPEND") {
            TaskAction::Suspend
        } else {
            return Err(self.unexpected("RESUME or SUSPEND"));
        };
        Ok(Command::AlterTask {
            if_exists,
            name,
            action,
        })
    }

    /// `DATA_RETENTION_TIME_IN_DAYS = n`、`COMMENT = '...'`（順不同）。
    fn retention_and_comment(&mut self) -> Result<(Option<i64>, Option<String>)> {
        let mut retention = None;
        let mut comment = None;
        loop {
            if self.eat_word("DATA_RETENTION_TIME_IN_DAYS") {
                self.equals();
                retention = Some(self.integer()?);
            } else if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else {
                break;
            }
        }
        Ok((retention, comment))
    }

    fn warehouse_options(&mut self) -> Result<WarehouseOptions> {
        let mut o = WarehouseOptions::default();
        self.eat_word("WITH");
        loop {
            self.eat_symbol(",");
            if self.eat_word("WAREHOUSE_SIZE") {
                self.equals();
                let size = match self.peek().map(|t| t.kind.clone()) {
                    Some(Kind::Str(s)) | Some(Kind::Word(s)) => {
                        self.pos += 1;
                        s
                    }
                    _ => return Err(self.unexpected("warehouse size")),
                };
                o.size = Some(size.to_ascii_uppercase());
            } else if self.eat_word("AUTO_SUSPEND") {
                self.equals();
                o.auto_suspend = Some(if self.eat_word("NULL") {
                    None
                } else {
                    let n = self.integer()?;
                    Some(u32::try_from(n).map_err(|_| {
                        Error::new(
                            ErrorCode::InvalidParameterValue,
                            "AUTO_SUSPEND must be a non-negative integer.",
                        )
                    })?)
                });
            } else if self.eat_word("AUTO_RESUME") {
                self.equals();
                o.auto_resume = Some(self.boolean()?);
            } else if self.eat_word("INITIALLY_SUSPENDED") {
                self.equals();
                o.initially_suspended = Some(self.boolean()?);
            } else if self.eat_word("MAX_CONCURRENCY_LEVEL") {
                self.equals();
                let n = self.integer()?;
                o.max_concurrency_level = Some(u32::try_from(n).map_err(|_| {
                    Error::new(
                        ErrorCode::InvalidParameterValue,
                        "MAX_CONCURRENCY_LEVEL must be a positive integer.",
                    )
                })?);
            } else if self.peek_word("COMMENT") {
                o.comment = self.comment_clause()?;
            } else {
                break;
            }
        }
        Ok(o)
    }

    fn clone_stmt(
        &mut self,
        object_type: ObjectType,
        mode: CreateMode,
        name: Name,
    ) -> Result<Command> {
        self.expect_word("CLONE")?;
        let source = self.name()?;
        let selector = if self.peek_word("AT") || self.peek_word("BEFORE") {
            if object_type != ObjectType::Table {
                return Err(unsupported("Historical schema or database CLONE", "future"));
            }
            let start = self.tokens[self.pos].start;
            self.pos += 1;
            self.expect_symbol("(")?;
            let mut depth = 1;
            while depth > 0 {
                if self.eat_symbol("(") {
                    depth += 1;
                } else if self.eat_symbol(")") {
                    depth -= 1;
                } else if self.at_end() {
                    return Err(self.unexpected(")"));
                } else {
                    self.pos += 1;
                }
            }
            let text = &self.sql[start..self.tokens[self.pos - 1].end];
            crate::time_travel::parse_selector(text)?;
            Some(text.to_owned())
        } else {
            None
        };
        let copy_grants = object_type == ObjectType::Table && self.eat_words(&["COPY", "GRANTS"]);
        Ok(Command::Clone {
            object_type,
            mode,
            name,
            source,
            selector,
            copy_grants,
        })
    }

    fn create_table(&mut self, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.name()?;
        if self.peek_word("AS") {
            return Err(unsupported("CREATE TABLE ... AS SELECT", "1A"));
        }
        if self.eat_word("LIKE") {
            let source = self.name()?;
            if self.peek_words(&["COPY", "GRANTS"]) {
                return Err(unsupported("COPY GRANTS", "1B"));
            }
            return Ok(Command::CreateTableLike { mode, name, source });
        }
        if self.peek_word("CLONE") {
            return self.clone_stmt(ObjectType::Table, mode, name);
        }
        self.expect_symbol("(")?;
        let mut columns = Vec::new();
        let mut keys = Vec::new();
        loop {
            if !self.table_constraint(&mut keys)? {
                columns.push(self.column_def(&mut keys)?);
            }
            if self.eat_symbol(",") {
                continue;
            }
            self.expect_symbol(")")?;
            break;
        }
        if columns.is_empty() {
            return Err(syntax("a table needs at least one column"));
        }
        let mut comment = None;
        loop {
            if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else if self.peek_words(&["CLUSTER", "BY"]) {
                return Err(unsupported("CREATE TABLE ... CLUSTER BY", "future"));
            } else if self.peek_word("DATA_RETENTION_TIME_IN_DAYS") {
                return Err(unsupported("DATA_RETENTION_TIME_IN_DAYS on tables", "1B"));
            } else {
                break;
            }
        }
        Ok(Command::CreateTable {
            mode,
            name,
            columns,
            keys,
            comment,
        })
    }

    fn references(&mut self) -> Result<KeyKind> {
        self.expect_word("REFERENCES")?;
        let table = self.name()?;
        let columns = if self.peek_symbol("(") {
            self.ident_list()?
        } else {
            Vec::new()
        };
        Ok(KeyKind::Foreign { table, columns })
    }

    fn table_constraint(&mut self, keys: &mut Vec<TableKey>) -> Result<bool> {
        let start = self.pos;
        let name = self
            .eat_word("CONSTRAINT")
            .then(|| self.ident())
            .transpose()?;
        let kind = if self.eat_words(&["PRIMARY", "KEY"]) {
            Some(KeyKind::Primary)
        } else if self.eat_word("UNIQUE") {
            Some(KeyKind::Unique)
        } else if self.eat_words(&["FOREIGN", "KEY"]) {
            None
        } else {
            self.pos = start;
            return Ok(false);
        };
        if !self.ddl_v2 {
            // 旧ログでは制約本体を検査せずに読み飛ばしていた。
            self.skip_to_list_end()?;
            return Ok(true);
        }
        let columns = self.ident_list()?;
        let kind = match kind {
            Some(k) => k,
            None => self.references()?,
        };
        keys.push(TableKey {
            name,
            columns,
            kind,
        });
        Ok(true)
    }

    /// 括弧の深さ0の `,` か `)` の手前まで進む。
    fn skip_to_list_end(&mut self) -> Result<()> {
        let mut depth = 0usize;
        while let Some(t) = self.peek() {
            if t.is_symbol("(") {
                depth += 1;
            } else if t.is_symbol(")") {
                if depth == 0 {
                    return Ok(());
                }
                depth -= 1;
            } else if t.is_symbol(",") && depth == 0 {
                return Ok(());
            }
            self.pos += 1;
        }
        Err(syntax("syntax error: unexpected end of statement"))
    }

    /// 型の名前（例: `NUMBER(10,2)`、`DOUBLE PRECISION`、`TIMESTAMP_NTZ(9)`）。大文字にする。
    fn data_type(&mut self) -> Result<String> {
        let mut out = match self.peek().map(|t| t.kind.clone()) {
            Some(Kind::Word(w)) => {
                self.pos += 1;
                w.to_ascii_uppercase()
            }
            _ => return Err(self.unexpected("data type")),
        };
        if out == "VECTOR" {
            if !self.eat_symbol("(") {
                return Err(syntax("VECTOR requires (FLOAT, n)."));
            }
            let element = match self.peek().map(|t| t.kind.clone()) {
                Some(Kind::Word(w)) => {
                    self.pos += 1;
                    w.to_ascii_uppercase()
                }
                _ => return Err(self.unexpected("VECTOR element type")),
            };
            if element != VECTOR_ELEMENT_TYPE {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    format!("VECTOR element type must be {VECTOR_ELEMENT_TYPE}."),
                ));
            }
            self.expect_symbol(",")?;
            let dimension = match self.peek().map(|t| t.kind.clone()) {
                Some(Kind::Number(n)) => {
                    self.pos += 1;
                    n.parse::<u32>().map_err(|_| {
                        syntax(format!("VECTOR dimension must be an integer, got '{n}'."))
                    })?
                }
                _ => return Err(self.unexpected("VECTOR dimension")),
            };
            self.expect_symbol(")")?;
            let ty = VectorType::new(dimension)?;
            return Ok(format!(
                "VECTOR({},{})",
                VECTOR_ELEMENT_TYPE,
                ty.dimension()
            ));
        }
        for second in ["PRECISION", "VARYING"] {
            if self.eat_word(second) {
                out.push(' ');
                out.push_str(second);
            }
        }
        if self.eat_symbol("(") {
            out.push('(');
            let mut first = true;
            loop {
                if !first {
                    out.push(',');
                }
                first = false;
                match self.peek().map(|t| t.kind.clone()) {
                    Some(Kind::Number(n)) => {
                        self.pos += 1;
                        out.push_str(&n);
                    }
                    _ => return Err(self.unexpected("type argument")),
                }
                if self.eat_symbol(",") {
                    continue;
                }
                self.expect_symbol(")")?;
                break;
            }
            out.push(')');
        }
        Ok(out)
    }

    fn column_def(&mut self, keys: &mut Vec<TableKey>) -> Result<ColumnDef> {
        let name = self.ident()?;
        let data_type = self.data_type()?;
        let mut nullable = true;
        let mut default = None;
        let mut comment = None;
        let mut masking = None;
        loop {
            if self.eat_words(&["NOT", "NULL"]) {
                nullable = false;
            } else if self.eat_word("NULL") {
                nullable = true;
            } else if self.eat_word("DEFAULT") {
                default = Some(self.column_default()?);
            } else if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else if self.ddl_v2
                && (self.peek_word("CONSTRAINT")
                    || self.peek_words(&["PRIMARY", "KEY"])
                    || self.peek_word("UNIQUE")
                    || self.peek_word("REFERENCES"))
            {
                let key_name = self
                    .eat_word("CONSTRAINT")
                    .then(|| self.ident())
                    .transpose()?;
                let kind = if self.eat_words(&["PRIMARY", "KEY"]) {
                    KeyKind::Primary
                } else if self.eat_word("UNIQUE") {
                    KeyKind::Unique
                } else {
                    self.references()?
                };
                keys.push(TableKey {
                    name: key_name,
                    columns: vec![name.clone()],
                    kind,
                });
            } else if self.eat_words(&["PRIMARY", "KEY"]) || self.eat_word("UNIQUE") {
                // 旧ログの列制約も読み飛ばす。
            } else if self.eat_word("REFERENCES") {
                self.name()?;
                if self.eat_symbol("(") {
                    self.skip_to_list_end()?;
                    self.expect_symbol(")")?;
                }
            } else if self.peek_word("COLLATE") {
                return Err(unsupported("COLLATE", "2"));
            } else if self.peek_word("AUTOINCREMENT") || self.peek_word("IDENTITY") {
                return Err(unsupported("AUTOINCREMENT and IDENTITY", "1B"));
            } else if self.peek_words(&["WITH", "MASKING", "POLICY"])
                || self.peek_words(&["MASKING", "POLICY"])
            {
                self.eat_word("WITH");
                self.pos += 2;
                let policy = self.name()?;
                let using = if self.eat_word("USING") {
                    self.ident_list()?
                } else {
                    Vec::new()
                };
                masking = Some(ColumnMasking { policy, using });
            } else {
                break;
            }
        }
        Ok(ColumnDef {
            name,
            data_type,
            nullable,
            default,
            comment,
            masking,
        })
    }

    /// 列の既定値の式。深さ0の `,`・`)`・制約の語の手前までを切り出し、sqlparserで確かめる。
    fn column_default(&mut self) -> Result<String> {
        let start = self.pos;
        let mut depth = 0usize;
        while let Some(t) = self.peek() {
            if self.pos > start && depth == 0 {
                let stop = t.is_symbol(",")
                    || t.is_symbol(")")
                    || [
                        "NOT",
                        "NULL",
                        "COMMENT",
                        "PRIMARY",
                        "UNIQUE",
                        "REFERENCES",
                        "WITH",
                        "MASKING",
                    ]
                    .iter()
                    .any(|kw| t.is_word(kw));
                if stop {
                    break;
                }
            }
            if t.is_symbol("(") {
                depth += 1;
            } else if t.is_symbol(")") {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.unexpected("default expression"));
        }
        let text = &self.sql[self.tokens[start].start..self.tokens[self.pos - 1].end];
        query::check_expr(text)?;
        Ok(text.to_string())
    }

    fn create_view(&mut self, or_replace: bool, secure: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.name()?;
        let mut columns = Vec::new();
        let mut column_comments = Vec::new();
        if self.eat_symbol("(") {
            loop {
                columns.push(self.ident()?);
                column_comments.push(if self.peek_word("COMMENT") {
                    self.comment_clause()?
                } else {
                    None
                });
                if self.eat_symbol(",") {
                    continue;
                }
                self.expect_symbol(")")?;
                break;
            }
        }
        let mut comment = None;
        loop {
            if self.peek_word("COMMENT") {
                comment = self.comment_clause()?;
            } else if self.peek_words(&["COPY", "GRANTS"]) {
                return Err(unsupported("COPY GRANTS", "1B"));
            } else {
                break;
            }
        }
        self.expect_word("AS")?;
        let start = self.pos;
        let text = self.rest_from(start)?;
        query::check_query(&text)?;
        Ok(Command::CreateView {
            mode,
            secure,
            name,
            columns,
            column_comments,
            query: text,
            comment,
        })
    }

    /// `AS (arg type, ...) RETURNS type -> body [COMMENT = '...']`。
    fn create_policy(&mut self, policy_type: PolicyType, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.name()?;
        self.expect_word("AS")?;
        self.expect_symbol("(")?;
        let mut args = Vec::new();
        if !self.peek_symbol(")") {
            loop {
                let arg = self.ident()?;
                let data_type = self.data_type()?;
                args.push(PolicyArg {
                    name: arg,
                    data_type,
                });
                if self.eat_symbol(",") {
                    continue;
                }
                break;
            }
        }
        self.expect_symbol(")")?;
        if args.is_empty() {
            return Err(syntax("a policy needs at least one argument"));
        }
        let mut seen = std::collections::BTreeSet::new();
        if let Some(dup) = args.iter().find(|a| !seen.insert(a.name.clone())) {
            return Err(syntax(format!("duplicate argument name '{}'", dup.name)));
        }
        self.expect_word("RETURNS")?;
        let return_type = self.data_type()?;
        if policy_type == PolicyType::RowAccess && return_type != "BOOLEAN" {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "A row access policy must return BOOLEAN.",
            ));
        }
        self.expect_symbol("->")?;
        let (body, comment) = self.policy_body()?;
        Ok(Command::CreatePolicy {
            policy_type,
            mode,
            name,
            args,
            return_type,
            body,
            comment,
        })
    }

    /// ポリシーの本体の式。深さ0の `COMMENT =` があれば、その手前までを本体にする。
    fn policy_body(&mut self) -> Result<(String, Option<String>)> {
        let start = self.pos;
        let mut depth = 0usize;
        let mut end = self.tokens.len();
        if end > start && self.tokens[end - 1].is_symbol(";") {
            end -= 1;
        }
        let mut body_end = end;
        let mut i = start;
        while i < end {
            let t = &self.tokens[i];
            if t.is_symbol("(") {
                depth += 1;
            } else if t.is_symbol(")") {
                depth = depth.saturating_sub(1);
            } else if depth == 0
                && i > start
                && t.is_word("COMMENT")
                && self.tokens.get(i + 1).is_some_and(|n| n.is_symbol("="))
            {
                body_end = i;
                break;
            }
            i += 1;
        }
        if body_end <= start {
            return Err(self.unexpected("policy body"));
        }
        let body = self.sql[self.tokens[start].start..self.tokens[body_end - 1].end].to_string();
        query::check_expr(&body)?;
        self.pos = body_end;
        let comment = self.comment_clause()?;
        Ok((body, comment))
    }

    fn alter(&mut self) -> Result<Command> {
        if self.eat_word("OPERATION") {
            let id = self.string()?;
            self.expect_word("RECONCILE")?;
            return Ok(Command::ReconcileOperation { id });
        }
        if self.eat_word("SESSION") {
            return Ok(Command::AlterSession {
                change: self.param_change()?,
            });
        }
        if self.eat_word("ACCOUNT") {
            return Ok(Command::AlterAccount {
                change: self.param_change()?,
            });
        }
        if self.peek_words(&["ML", "MODEL"]) {
            self.pos += 2;
            let name = self.name()?;
            self.expect_word("RETRAIN")?;
            return Ok(Command::AlterMlModel { name });
        }
        let Some(kind) = self.kind() else {
            return Err(self.unexpected("object type"));
        };
        match kind {
            ObjectType::Sequence => self.sequence(None),
            ObjectType::Stage | ObjectType::FileFormat => self.storage(kind, None),
            ObjectType::User => self.alter_user(),
            ObjectType::Role => {
                let if_exists = self.eat_words(&["IF", "EXISTS"]);
                let name = self.simple_name()?;
                if !self.eat_words(&["RENAME", "TO"]) {
                    return Err(self.unexpected("RENAME TO"));
                }
                let new_name = self.simple_name()?;
                Ok(Command::Rename {
                    object_type: ObjectType::Role,
                    if_exists,
                    name: Name::simple(name),
                    new_name: Name::simple(new_name),
                })
            }
            ObjectType::MaskingPolicy | ObjectType::RowAccessPolicy => {
                let policy_type = if kind == ObjectType::MaskingPolicy {
                    PolicyType::Masking
                } else {
                    PolicyType::RowAccess
                };
                let if_exists = self.eat_words(&["IF", "EXISTS"]);
                let name = self.name()?;
                if self.eat_words(&["RENAME", "TO"]) {
                    let new_name = qualify_like(self.name()?, &name);
                    return Ok(Command::Rename {
                        object_type: kind,
                        if_exists,
                        name,
                        new_name,
                    });
                }
                let comment = if self.eat_words(&["UNSET", "COMMENT"]) {
                    Some(None)
                } else if self.peek_words(&["SET", "COMMENT"]) {
                    self.pos += 1;
                    Some(self.comment_clause()?)
                } else {
                    None
                };
                if let Some(comment) = comment {
                    return Ok(Command::AlterPolicyComment {
                        policy_type,
                        if_exists,
                        name,
                        comment,
                    });
                }
                if self.peek_words(&["SET", "TAG"]) || self.peek_words(&["UNSET", "TAG"]) {
                    return Err(unsupported("tags", "2"));
                }
                if !self.eat_words(&["SET", "BODY"]) {
                    return Err(
                        self.unexpected("RENAME TO, SET BODY, SET COMMENT or UNSET COMMENT")
                    );
                }
                self.expect_symbol("->")?;
                let start = self.pos;
                let body = self.rest_from(start)?;
                query::check_expr(&body)?;
                Ok(Command::AlterPolicyBody {
                    policy_type,
                    if_exists,
                    name,
                    body,
                })
            }
            ObjectType::ResourceMonitor => {
                let if_exists = self.eat_words(&["IF", "EXISTS"]);
                let name = self.simple_name()?;
                if !self.eat_words(&["RENAME", "TO"]) {
                    return Err(self.unexpected("RENAME TO"));
                }
                let new_name = self.simple_name()?;
                Ok(Command::Rename {
                    object_type: ObjectType::ResourceMonitor,
                    if_exists,
                    name: Name::simple(name),
                    new_name: Name::simple(new_name),
                })
            }
            ObjectType::Tag => {
                let if_exists = self.eat_words(&["IF", "EXISTS"]);
                let name = self.name()?;
                if self.eat_words(&["RENAME", "TO"]) {
                    let new_name = qualify_like(self.name()?, &name);
                    return Ok(Command::Rename {
                        object_type: ObjectType::Tag,
                        if_exists,
                        name,
                        new_name,
                    });
                }
                if self.eat_words(&["SET", "MASKING", "POLICY"]) {
                    self.equals();
                    let policy = self.name()?;
                    return Ok(Command::AlterTagMasking {
                        if_exists,
                        name,
                        set: true,
                        policy: Some(policy),
                    });
                }
                if self.eat_words(&["UNSET", "MASKING", "POLICY"]) {
                    let policy = if self.at_end() {
                        None
                    } else {
                        Some(self.name()?)
                    };
                    return Ok(Command::AlterTagMasking {
                        if_exists,
                        name,
                        set: false,
                        policy,
                    });
                }
                Err(self.unexpected("RENAME TO, SET MASKING POLICY or UNSET MASKING POLICY"))
            }
            ObjectType::Warehouse => self.alter_warehouse(),
            ObjectType::Task => self.alter_task(),
            ObjectType::StorageIntegration => self.alter_storage_integration(),
            ObjectType::Pipe => self.alter_pipe(),
            ObjectType::Database | ObjectType::Schema => self.alter_container(kind),
            ObjectType::Table | ObjectType::View => {
                let if_exists = self.eat_words(&["IF", "EXISTS"]);
                let target = self.name()?;
                if kind == ObjectType::Table && !if_exists && self.eat_words(&["SWAP", "WITH"]) {
                    return Ok(Command::Swap {
                        object_type: kind,
                        name: target,
                        other: self.name()?,
                    });
                }
                if self.eat_words(&["RENAME", "TO"]) {
                    let new_name = qualify_like(self.name()?, &target);
                    return Ok(Command::Rename {
                        object_type: kind,
                        if_exists,
                        name: target,
                        new_name,
                    });
                }
                if kind == ObjectType::Table && self.eat_words(&["SET", "TAG"]) {
                    let tags = self.tag_values()?;
                    if !self.at_end() {
                        return Err(self.unexpected("end of statement"));
                    }
                    return Ok(Command::SetTag {
                        table: target,
                        column: None,
                        tags,
                    });
                }
                if kind == ObjectType::Table && self.eat_words(&["UNSET", "TAG"]) {
                    let tags = self.tag_names()?;
                    if !self.at_end() {
                        return Err(self.unexpected("end of statement"));
                    }
                    return Ok(Command::UnsetTag {
                        table: target,
                        column: None,
                        tags,
                    });
                }
                if kind == ObjectType::View {
                    let change = if self.eat_words(&["SET", "SECURE"]) {
                        Some(RelationChange::Secure(true))
                    } else if self.eat_words(&["UNSET", "SECURE"]) {
                        Some(RelationChange::Secure(false))
                    } else if self.eat_words(&["UNSET", "COMMENT"]) {
                        Some(RelationChange::Comment(None))
                    } else if self.peek_words(&["SET", "COMMENT"]) {
                        self.pos += 1;
                        Some(RelationChange::Comment(self.comment_clause()?))
                    } else {
                        None
                    };
                    if let Some(change) = change {
                        return Ok(Command::AlterRelation {
                            object_type: kind,
                            if_exists,
                            name: target,
                            change,
                        });
                    }
                }
                if if_exists {
                    // テーブルの IF EXISTS は改名だけ（文法書）。
                    return Err(self.unexpected("RENAME TO"));
                }
                if kind == ObjectType::Table && self.eat_words(&["CLUSTER", "BY"]) {
                    let columns = self.ident_list()?;
                    return Ok(Command::ClusterBy {
                        table: target,
                        columns,
                    });
                }
                if kind == ObjectType::Table && self.peek_words(&["DROP", "CLUSTERING", "KEY"]) {
                    self.pos += 3;
                    return Ok(Command::DropClusteringKey { table: target });
                }
                if kind == ObjectType::Table && self.eat_word("COMPACT") {
                    return Ok(Command::Compact { table: target });
                }
                if kind == ObjectType::Table
                    && (self.peek_words(&["SET", "DATA_RETENTION_TIME_IN_DAYS"])
                        || self.peek_words(&["UNSET", "DATA_RETENTION_TIME_IN_DAYS"])
                        || self.peek_words(&["SET", "MAX_DATA_EXTENSION_TIME_IN_DAYS"])
                        || self.peek_words(&["UNSET", "MAX_DATA_EXTENSION_TIME_IN_DAYS"]))
                {
                    let set = self.peek_word("SET");
                    let extension = self
                        .peek_at(1)
                        .is_some_and(|t| t.is_word("MAX_DATA_EXTENSION_TIME_IN_DAYS"));
                    self.pos += 2;
                    let days = if set {
                        self.expect_symbol("=")?;
                        Some(self.signed_integer()?)
                    } else {
                        None
                    };
                    return Ok(Command::AlterRelation {
                        object_type: kind,
                        if_exists: false,
                        name: target,
                        change: if extension {
                            RelationChange::MaxDataExtensionDays(days)
                        } else {
                            RelationChange::RetentionDays(days)
                        },
                    });
                }
                if kind == ObjectType::Table
                    && self.peek_word("ADD")
                    && !self.peek_words(&["ADD", "ROW"])
                {
                    self.pos += 1;
                    self.eat_word("COLUMN");
                    let if_not_exists = self.eat_words(&["IF", "NOT", "EXISTS"]);
                    let mut keys = Vec::new();
                    let column = self.column_def(&mut keys)?;
                    return Ok(Command::AlterColumns {
                        table: target,
                        change: ColumnAlteration::Add {
                            keys,
                            if_not_exists,
                            column,
                        },
                    });
                }
                if kind == ObjectType::Table
                    && self.peek_word("DROP")
                    && !self.peek_words(&["DROP", "ROW"])
                {
                    self.pos += 1;
                    self.eat_word("COLUMN");
                    let if_exists = self.eat_words(&["IF", "EXISTS"]);
                    let columns = self.ident_list_bare()?;
                    return Ok(Command::AlterColumns {
                        table: target,
                        change: ColumnAlteration::Drop { if_exists, columns },
                    });
                }
                if kind == ObjectType::Table && self.eat_words(&["RENAME", "COLUMN"]) {
                    let from = self.ident()?;
                    self.expect_word("TO")?;
                    let to = self.ident()?;
                    return Ok(Command::AlterColumns {
                        table: target,
                        change: ColumnAlteration::Rename { from, to },
                    });
                }
                if self.eat_word("ADD") {
                    self.expect_words(&["ROW", "ACCESS", "POLICY"])?;
                    let policy = self.name()?;
                    self.expect_word("ON")?;
                    let columns = self.ident_list()?;
                    return Ok(Command::AlterRowAccess {
                        action: AddOrDrop::Add,
                        object_type: kind,
                        target,
                        policy,
                        columns,
                    });
                }
                if self.peek_words(&["DROP", "ROW", "ACCESS", "POLICY"]) {
                    self.pos += 4;
                    let policy = self.name()?;
                    return Ok(Command::AlterRowAccess {
                        action: AddOrDrop::Drop,
                        object_type: kind,
                        target,
                        policy,
                        columns: Vec::new(),
                    });
                }
                if kind == ObjectType::Table && (self.eat_word("MODIFY") || self.eat_word("ALTER"))
                {
                    self.eat_word("COLUMN");
                    let column = self.ident()?;
                    if self.eat_words(&["SET", "TAG"]) {
                        let tags = self.tag_values()?;
                        if !self.at_end() {
                            return Err(self.unexpected("end of statement"));
                        }
                        return Ok(Command::SetTag {
                            table: target,
                            column: Some(column),
                            tags,
                        });
                    }
                    if self.eat_words(&["UNSET", "TAG"]) {
                        let tags = self.tag_names()?;
                        if !self.at_end() {
                            return Err(self.unexpected("end of statement"));
                        }
                        return Ok(Command::UnsetTag {
                            table: target,
                            column: Some(column),
                            tags,
                        });
                    }
                    if self.eat_words(&["SET", "MASKING", "POLICY"]) {
                        let policy = self.name()?;
                        let using = if self.eat_word("USING") {
                            self.ident_list()?
                        } else {
                            Vec::new()
                        };
                        let force = self.eat_word("FORCE");
                        return Ok(Command::AlterColumnMasking {
                            table: target,
                            column,
                            policy: Some(policy),
                            using,
                            force,
                        });
                    }
                    if self.eat_words(&["UNSET", "MASKING", "POLICY"]) {
                        return Ok(Command::AlterColumnMasking {
                            table: target,
                            column,
                            policy: None,
                            using: Vec::new(),
                            force: false,
                        });
                    }
                    let comment = if self.eat_words(&["UNSET", "COMMENT"]) {
                        Some(None)
                    } else if self.peek_word("COMMENT") {
                        Some(self.comment_clause()?)
                    } else {
                        None
                    };
                    if let Some(comment) = comment {
                        return Ok(Command::AlterRelation {
                            object_type: kind,
                            if_exists: false,
                            name: target,
                            change: RelationChange::ColumnComment { column, comment },
                        });
                    }
                    if self.eat_words(&["SET", "DATA", "TYPE"]) || self.eat_word("TYPE") {
                        let data_type = self.data_type()?;
                        return Ok(Command::AlterColumns {
                            table: target,
                            change: ColumnAlteration::SetType { column, data_type },
                        });
                    }
                    if self.eat_words(&["DROP", "NOT", "NULL"]) {
                        return Ok(Command::AlterColumns {
                            table: target,
                            change: ColumnAlteration::DropNotNull(column),
                        });
                    }
                    if self.eat_words(&["SET", "NOT", "NULL"]) {
                        return Ok(Command::AlterColumns {
                            table: target,
                            change: ColumnAlteration::SetNotNull(column),
                        });
                    }
                    return Err(unsupported(
                        "this form of ALTER TABLE ... ALTER COLUMN",
                        "1A",
                    ));
                }
                Err(unsupported(
                    &format!("this form of ALTER {}", kind_keyword(kind)),
                    "1A",
                ))
            }
            _ => Err(unsupported(&format!("ALTER {}", kind_keyword(kind)), "1A")),
        }
    }

    /// パラメータの名前（引用符なしの語。大文字にする）。
    fn param_name(&mut self) -> Result<String> {
        match self.peek().map(|t| t.kind.clone()) {
            Some(Kind::Word(w)) => {
                self.pos += 1;
                Ok(w.to_ascii_uppercase())
            }
            _ => Err(self.unexpected("parameter name")),
        }
    }

    /// パラメータの値: 文字列・整数（負の数を含む）・`TRUE`／`FALSE`。
    fn param_literal(&mut self) -> Result<ParamLiteral> {
        if self.peek_word("TRUE") || self.peek_word("FALSE") {
            return Ok(ParamLiteral::Bool(self.boolean()?));
        }
        if self.peek().is_some_and(|t| matches!(t.kind, Kind::Str(_))) {
            return Ok(ParamLiteral::Str(self.string()?));
        }
        Ok(ParamLiteral::Int(self.signed_integer()?))
    }

    /// `SET p = v [,] p = v ...` または `UNSET p [, p ...]`。
    fn param_change(&mut self) -> Result<ParamChange> {
        if self.eat_word("SET") {
            let mut out = Vec::new();
            loop {
                let name = self.param_name()?;
                self.expect_symbol("=")?;
                out.push((name, self.param_literal()?));
                self.eat_symbol(",");
                if self.at_end() {
                    break;
                }
            }
            return Ok(ParamChange::Set(out));
        }
        if self.eat_word("UNSET") {
            return Ok(ParamChange::Unset(self.unset_names()?));
        }
        Err(self.unexpected("SET or UNSET"))
    }

    fn unset_names(&mut self) -> Result<Vec<String>> {
        let mut out = vec![self.param_name()?];
        while self.eat_symbol(",") {
            out.push(self.param_name()?);
        }
        Ok(out)
    }

    /// `ALTER USER [IF EXISTS] u SET ... | UNSET ...`。段階1Aの最初の範囲は、既定値（`DEFAULT_ROLE`・
    /// `DEFAULT_SECONDARY_ROLES`・`DEFAULT_WAREHOUSE`・`DEFAULT_NAMESPACE`）とパラメータと `SET DISABLED`・
    /// `SET EXTERNAL_ID`（外部IDは必須の属性なので `UNSET` はできない）。
    fn alter_user(&mut self) -> Result<Command> {
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.simple_name()?;
        if self.eat_words(&["RENAME", "TO"]) {
            let new_name = self.simple_name()?;
            return Ok(Command::Rename {
                object_type: ObjectType::User,
                if_exists,
                name: Name::simple(name),
                new_name: Name::simple(new_name),
            });
        }
        let change = if self.eat_word("SET") {
            let mut out = Vec::new();
            loop {
                let key = self.param_name()?;
                self.expect_symbol("=")?;
                if key.as_str() == "EXTERNAL_ID" {
                    out.push(self.external_id()?);
                } else {
                    out.push(self.user_setting(&key, true)?);
                }
                self.eat_symbol(",");
                if self.at_end() {
                    break;
                }
            }
            UserChange::Set(out)
        } else if self.eat_word("UNSET") {
            let names = self.unset_names()?;
            if names.iter().any(|n| n == "EXTERNAL_ID") {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "EXTERNAL_ID is required and cannot be unset (use SET EXTERNAL_ID to change it).",
                ));
            }
            UserChange::Unset(names)
        } else {
            return Err(self.unexpected("SET or UNSET"));
        };
        Ok(Command::AlterUser {
            if_exists,
            name,
            change,
        })
    }

    /// `EXTERNAL_ID = ` の後の `(ISSUER = '...' SUBJECT = '...')`（間の `,` は省ける。順は問わない。
    /// どちらも必須で、空にできない）。
    fn external_id(&mut self) -> Result<UserSetting> {
        self.expect_symbol("(")?;
        let (mut issuer, mut subject) = (None, None);
        loop {
            let key = self.param_name()?;
            self.expect_symbol("=")?;
            let slot = match key.as_str() {
                "ISSUER" => &mut issuer,
                "SUBJECT" => &mut subject,
                _ => return Err(self.unexpected("ISSUER or SUBJECT")),
            };
            if slot.is_some() {
                return Err(syntax(format!("{key} is given twice in EXTERNAL_ID")));
            }
            *slot = Some(self.string()?);
            self.eat_symbol(",");
            if self.eat_symbol(")") {
                break;
            }
        }
        match (issuer, subject) {
            (Some(issuer), Some(subject)) if !issuer.is_empty() && !subject.is_empty() => {
                Ok(UserSetting::ExternalId { issuer, subject })
            }
            _ => Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "EXTERNAL_ID needs both ISSUER and SUBJECT, and neither can be empty.",
            )),
        }
    }

    /// `CREATE [OR REPLACE] RESOURCE MONITOR [IF NOT EXISTS] m WITH CREDIT_QUOTA = n
    /// TRIGGERS ON p PERCENT DO NOTIFY|SUSPEND|SUSPEND_IMMEDIATE [ON ...]`（仕様書 §9.13.3）。
    fn create_resource_monitor(&mut self, or_replace: bool) -> Result<Command> {
        let mode = self.create_mode(or_replace)?;
        let name = self.simple_name()?;
        self.expect_word("WITH")?;
        self.expect_word("CREDIT_QUOTA")?;
        self.equals();
        let quota = self.signed_integer()?;
        if quota <= 0 {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "CREDIT_QUOTA must be a positive integer.",
            ));
        }
        let credit_quota = u64::try_from(quota).map_err(|_| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "CREDIT_QUOTA is out of range.",
            )
        })?;
        self.expect_word("TRIGGERS")?;
        let mut triggers = Vec::new();
        loop {
            self.expect_word("ON")?;
            let percent = self.signed_integer()?;
            if percent <= 0 || percent > i64::from(u32::MAX) {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "Trigger thresholds must be positive integers.",
                ));
            }
            self.expect_word("PERCENT")?;
            self.expect_word("DO")?;
            let action = if self.eat_word("NOTIFY") {
                CmdMonitorAction::Notify
            } else if self.eat_word("SUSPEND_IMMEDIATE") {
                CmdMonitorAction::SuspendImmediate
            } else if self.eat_word("SUSPEND") {
                CmdMonitorAction::Suspend
            } else {
                return Err(self.unexpected("NOTIFY, SUSPEND or SUSPEND_IMMEDIATE"));
            };
            triggers.push(CmdMonitorTrigger {
                percent: percent as u32,
                action,
            });
            if !self.peek_word("ON") {
                break;
            }
        }
        ResourceMonitorDetail {
            credit_quota,
            triggers: triggers
                .iter()
                .map(|t| CoreMonitorTrigger {
                    percent: t.percent,
                    action: match t.action {
                        CmdMonitorAction::Notify => CoreMonitorAction::Notify,
                        CmdMonitorAction::Suspend => CoreMonitorAction::Suspend,
                        CmdMonitorAction::SuspendImmediate => CoreMonitorAction::SuspendImmediate,
                    },
                })
                .collect(),
        }
        .validate()?;
        Ok(Command::CreateResourceMonitor {
            mode,
            name,
            credit_quota,
            triggers,
        })
    }

    /// `ALTER WAREHOUSE [IF EXISTS] w SET ... | UNSET ... | RENAME TO ... | SUSPEND | RESUME [IF SUSPENDED]
    /// | ABORT ALL QUERIES`。
    fn alter_warehouse(&mut self) -> Result<Command> {
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.simple_name()?;
        if self.eat_words(&["RENAME", "TO"]) {
            let new_name = self.simple_name()?;
            return Ok(Command::Rename {
                object_type: ObjectType::Warehouse,
                if_exists,
                name: Name::simple(name),
                new_name: Name::simple(new_name),
            });
        }
        let state_change = if self.eat_word("SUSPEND") {
            Some(WarehouseChange::Suspend)
        } else if self.eat_words(&["ABORT", "ALL", "QUERIES"]) {
            Some(WarehouseChange::AbortAllQueries)
        } else if self.eat_word("RESUME") {
            Some(WarehouseChange::Resume {
                if_suspended: self.eat_words(&["IF", "SUSPENDED"]),
            })
        } else {
            None
        };
        if let Some(change) = state_change {
            if !self.at_end() {
                return Err(self.unexpected("end of statement"));
            }
            return Ok(Command::AlterWarehouse {
                if_exists,
                name,
                change,
            });
        }
        if self.peek_words(&["SET", "RESOURCE_MONITOR"]) {
            self.pos += 2;
            self.expect_symbol("=")?;
            let monitor = self.simple_name()?;
            if !self.at_end() {
                return Err(self.unexpected("end of statement"));
            }
            return Ok(Command::AlterWarehouse {
                if_exists,
                name,
                change: WarehouseChange::SetResourceMonitor { name: monitor },
            });
        }
        if self.peek_words(&["UNSET", "RESOURCE_MONITOR"]) {
            self.pos += 2;
            if !self.at_end() {
                return Err(self.unexpected("end of statement"));
            }
            return Ok(Command::AlterWarehouse {
                if_exists,
                name,
                change: WarehouseChange::UnsetResourceMonitor,
            });
        }
        let change = if self.eat_word("SET") {
            let mut options = WarehouseOptions::default();
            let mut params = Vec::new();
            loop {
                let o = self.warehouse_options()?;
                options.size = o.size.or(options.size);
                options.auto_suspend = o.auto_suspend.or(options.auto_suspend);
                options.auto_resume = o.auto_resume.or(options.auto_resume);
                options.initially_suspended = o.initially_suspended.or(options.initially_suspended);
                options.max_concurrency_level =
                    o.max_concurrency_level.or(options.max_concurrency_level);
                options.comment = o.comment.or(options.comment);
                self.eat_symbol(",");
                if self.at_end() {
                    break;
                }
                let key = self.param_name()?;
                self.expect_symbol("=")?;
                params.push((key, self.param_literal()?));
            }
            if options == WarehouseOptions::default() && params.is_empty() {
                return Err(self.unexpected("warehouse property"));
            }
            WarehouseChange::Set { options, params }
        } else if self.eat_word("UNSET") {
            WarehouseChange::Unset(self.unset_names()?)
        } else {
            return Err(
                self.unexpected("SET, UNSET, RENAME TO, SUSPEND, RESUME or ABORT ALL QUERIES")
            );
        };
        Ok(Command::AlterWarehouse {
            if_exists,
            name,
            change,
        })
    }

    /// `ALTER DATABASE | SCHEMA`（`ALTER` と種類の後）。
    fn alter_container(&mut self, kind: ObjectType) -> Result<Command> {
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = if kind == ObjectType::Database {
            Name::simple(self.simple_name()?)
        } else {
            self.name()?
        };
        if !if_exists && self.eat_words(&["SWAP", "WITH"]) {
            return Ok(Command::Swap {
                object_type: kind,
                name,
                other: self.name()?,
            });
        }
        if self.eat_words(&["RENAME", "TO"]) {
            let new_name = if kind == ObjectType::Database {
                Name::simple(self.simple_name()?)
            } else {
                // 新しい名前にデータベースがなければ、元のスキーマのデータベースで解く。
                qualify_like(self.name()?, &name)
            };
            return Ok(Command::Rename {
                object_type: kind,
                if_exists,
                name,
                new_name,
            });
        }
        let change = if self.eat_word("SET") {
            let mut comment = None;
            let mut params = Vec::new();
            loop {
                self.eat_symbol(",");
                if self.at_end() {
                    break;
                }
                if self.peek_word("COMMENT") {
                    comment = self.comment_clause()?;
                    continue;
                }
                let key = self.param_name()?;
                self.expect_symbol("=")?;
                params.push((key, self.param_literal()?));
            }
            if comment.is_none() && params.is_empty() {
                return Err(self.unexpected("property"));
            }
            ContainerChange::Set { comment, params }
        } else if self.eat_word("UNSET") {
            ContainerChange::Unset(self.unset_names()?)
        } else if kind == ObjectType::Schema
            && (self.peek_words(&["ENABLE", "MANAGED", "ACCESS"])
                || self.peek_words(&["DISABLE", "MANAGED", "ACCESS"]))
        {
            let on = self.eat_word("ENABLE");
            if !on {
                self.eat_word("DISABLE");
            }
            self.pos += 2;
            ContainerChange::ManagedAccess(on)
        } else if kind == ObjectType::Schema {
            return Err(self.unexpected("SET, UNSET, RENAME TO, ENABLE or DISABLE MANAGED ACCESS"));
        } else {
            return Err(self.unexpected("SET, UNSET or RENAME TO"));
        };
        Ok(Command::AlterContainer {
            object_type: kind,
            if_exists,
            name,
            change,
        })
    }

    /// ユーザーの属性の `=` の後の値。`identity` が真なら、名前・表示名・メールアドレス・コメント・無効化も受け付ける。
    /// 外部IDは [`Parser::external_id`] で読む。
    fn user_setting(&mut self, key: &str, identity: bool) -> Result<UserSetting> {
        Ok(match key {
            "DEFAULT_ROLE" => UserSetting::DefaultRole(self.simple_name()?),
            "DEFAULT_WAREHOUSE" => UserSetting::DefaultWarehouse(self.simple_name()?),
            "DEFAULT_NAMESPACE" => {
                let n = self.name()?;
                if n.0.len() > 2 {
                    return Err(syntax("DEFAULT_NAMESPACE has one or two parts"));
                }
                UserSetting::DefaultNamespace(n)
            }
            "DEFAULT_SECONDARY_ROLES" => {
                self.expect_symbol("(")?;
                let all = if self.eat_symbol(")") {
                    false
                } else {
                    let v = self.string()?;
                    if !v.eq_ignore_ascii_case("ALL") {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "DEFAULT_SECONDARY_ROLES must be ('ALL') or ().",
                        ));
                    }
                    self.expect_symbol(")")?;
                    true
                };
                UserSetting::DefaultSecondaryRoles(all)
            }
            "LOGIN_NAME" if identity => UserSetting::LoginName(self.string()?),
            "DISPLAY_NAME" if identity => UserSetting::DisplayName(self.string()?),
            "EMAIL" if identity => UserSetting::Email(self.string()?),
            "COMMENT" if identity => UserSetting::Comment(self.string()?),
            "DISABLED" if identity => UserSetting::Disabled(self.boolean()?),
            "PASSWORD" | "RSA_PUBLIC_KEY" | "RSA_PUBLIC_KEY_2" => {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    format!("{key} is not supported (sign-in is through the identity provider)."),
                ));
            }
            _ => UserSetting::Param(key.to_string(), self.param_literal()?),
        })
    }

    /// `(a, b, ...)`。
    fn ident_list(&mut self) -> Result<Vec<String>> {
        self.expect_symbol("(")?;
        let mut out = Vec::new();
        loop {
            out.push(self.ident()?);
            if self.eat_symbol(",") {
                continue;
            }
            self.expect_symbol(")")?;
            break;
        }
        Ok(out)
    }

    /// 括弧のない `a, b, ...`。
    fn ident_list_bare(&mut self) -> Result<Vec<String>> {
        let mut out = vec![self.ident()?];
        while self.eat_symbol(",") {
            out.push(self.ident()?);
        }
        Ok(out)
    }

    fn drop_stmt(&mut self) -> Result<Command> {
        if self.peek_words(&["AI", "MODEL"]) {
            self.pos += 2;
            let if_exists = self.eat_words(&["IF", "EXISTS"]);
            let name = Name::simple(self.simple_name()?);
            return Ok(Command::Drop {
                signature: None,
                object_type: ObjectType::AiModel,
                if_exists,
                name,
            });
        }
        if self.peek_words(&["ML", "MODEL"]) {
            self.pos += 2;
            let if_exists = self.eat_words(&["IF", "EXISTS"]);
            let name = self.name()?;
            return Ok(Command::Drop {
                signature: None,
                object_type: ObjectType::MlModel,
                if_exists,
                name,
            });
        }
        let kind = self.expect_kind()?;
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.name()?;
        match kind {
            ObjectType::Role
            | ObjectType::Warehouse
            | ObjectType::Database
            | ObjectType::Schema
            | ObjectType::Table
            | ObjectType::View
            | ObjectType::MaskingPolicy
            | ObjectType::RowAccessPolicy
            | ObjectType::Stage
            | ObjectType::FileFormat
            | ObjectType::Sequence
            | ObjectType::Function
            | ObjectType::User
            | ObjectType::Stream
            | ObjectType::Task
            | ObjectType::Pipe
            | ObjectType::StorageIntegration
            | ObjectType::ResourceMonitor
            | ObjectType::Tag
            | ObjectType::AiModel
            | ObjectType::MlModel => {}
        }
        // CASCADE・RESTRICT は受け付けて無視する（依存の扱いはコアの規則に従う）。
        let _ = self.eat_word("CASCADE") || self.eat_word("RESTRICT");
        Ok(Command::Drop {
            signature: self.function_types(kind)?,
            object_type: kind,
            if_exists,
            name,
        })
    }

    /// 権限の並び（`ON` の手前まで）。
    fn privileges(&mut self) -> Result<Privileges> {
        if self.eat_word("ALL") {
            self.eat_word("PRIVILEGES");
            return Ok(Privileges::All);
        }
        let mut list = Vec::new();
        loop {
            let mut words: Vec<String> = Vec::new();
            while let Some(t) = self.peek() {
                if t.is_word("ON") || t.is_symbol(",") {
                    break;
                }
                match &t.kind {
                    Kind::Word(w) => words.push(w.to_ascii_uppercase()),
                    _ => return Err(self.unexpected("privilege")),
                }
                self.pos += 1;
            }
            if words.is_empty() {
                return Err(self.unexpected("privilege"));
            }
            list.push(words.join(" "));
            if self.eat_symbol(",") {
                continue;
            }
            break;
        }
        Ok(Privileges::List(list))
    }

    /// `IN DATABASE d` か `IN SCHEMA s`。
    fn container(&mut self) -> Result<Container> {
        self.expect_word("IN")?;
        if self.eat_word("DATABASE") {
            Ok(Container::Database(Name::simple(self.simple_name()?)))
        } else if self.eat_word("SCHEMA") {
            let n = self.name()?;
            if n.0.len() > 2 {
                return Err(syntax("a schema name has one or two parts"));
            }
            Ok(Container::Schema(n))
        } else {
            Err(self.unexpected("DATABASE or SCHEMA"))
        }
    }

    /// `ON` の後の対象。
    fn grant_on(&mut self, allow_bulk: bool) -> Result<GrantOn> {
        if self.eat_word("ACCOUNT") {
            return Ok(GrantOn::Account);
        }
        if allow_bulk && (self.peek_word("ALL") || self.peek_word("FUTURE")) {
            let future = self.eat_word("FUTURE");
            if !future {
                self.pos += 1;
            }
            let object_type = self
                .kind_plural()
                .ok_or_else(|| self.unexpected("object type (plural)"))?;
            let container = self.container()?;
            return Ok(if future {
                GrantOn::Future {
                    object_type,
                    container,
                }
            } else {
                GrantOn::All {
                    object_type,
                    container,
                }
            });
        }
        let object_type = self.expect_kind()?;
        let name = self.name()?;
        Ok(GrantOn::Object {
            object_type,
            name,
            signature: if self.peek_symbol("(") {
                self.function_types(object_type)?
            } else {
                None
            },
        })
    }

    /// `TO|FROM [ROLE] r`（ロール以外は未対応）。
    fn role_grantee(&mut self) -> Result<String> {
        if self.peek_words(&["DATABASE", "ROLE"]) {
            return Err(unsupported("database roles", "2"));
        }
        if self.peek_word("SHARE") {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Shares are not supported.",
            ));
        }
        self.eat_word("ROLE");
        self.simple_name()
    }

    fn grantee(&mut self) -> Result<Grantee> {
        if self.eat_word("USER") {
            Ok(Grantee::User(self.simple_name()?))
        } else {
            self.expect_word("ROLE")?;
            Ok(Grantee::Role(self.simple_name()?))
        }
    }

    fn grant(&mut self) -> Result<Command> {
        if self.peek_words(&["USAGE", "ON", "AI", "MODEL"]) {
            self.pos += 4;
            let name = Name::simple(self.simple_name()?);
            self.expect_word("TO")?;
            let to = self.role_grantee()?;
            return Ok(Command::Grant {
                privileges: Privileges::List(vec!["USAGE".into()]),
                on: GrantOn::Object {
                    signature: None,
                    object_type: ObjectType::AiModel,
                    name,
                },
                to,
                with_grant_option: false,
            });
        }
        if self.peek_words(&["USAGE", "ON", "ML", "MODEL"]) {
            self.pos += 4;
            let name = self.name()?;
            self.expect_word("TO")?;
            let to = self.role_grantee()?;
            return Ok(Command::Grant {
                privileges: Privileges::List(vec!["USAGE".into()]),
                on: GrantOn::Object {
                    signature: None,
                    object_type: ObjectType::MlModel,
                    name,
                },
                to,
                with_grant_option: false,
            });
        }
        if self.eat_word("ROLE") {
            let role = self.simple_name()?;
            self.expect_word("TO")?;
            let to = self.grantee()?;
            return Ok(Command::GrantRole { role, to });
        }
        if self.peek_words(&["DATABASE", "ROLE"]) {
            return Err(unsupported("database roles", "2"));
        }
        if self.eat_word("OWNERSHIP") {
            self.expect_word("ON")?;
            let on = self.grant_on(true)?;
            if matches!(on, GrantOn::Account | GrantOn::Future { .. }) {
                return Err(syntax(
                    "OWNERSHIP can be granted on an object or ON ALL ... IN",
                ));
            }
            self.expect_word("TO")?;
            let to = self.role_grantee()?;
            let current_grants = if self.eat_words(&["COPY", "CURRENT", "GRANTS"]) {
                Some(CurrentGrants::Copy)
            } else if self.eat_words(&["REVOKE", "CURRENT", "GRANTS"]) {
                Some(CurrentGrants::Revoke)
            } else {
                None
            };
            return Ok(Command::GrantOwnership {
                on,
                to,
                current_grants,
            });
        }
        let privileges = self.privileges()?;
        self.expect_word("ON")?;
        let on = self.grant_on(true)?;
        self.expect_word("TO")?;
        let to = self.role_grantee()?;
        let with_grant_option = self.eat_words(&["WITH", "GRANT", "OPTION"]);
        Ok(Command::Grant {
            privileges,
            on,
            to,
            with_grant_option,
        })
    }

    fn revoke(&mut self) -> Result<Command> {
        if self.peek_words(&["USAGE", "ON", "AI", "MODEL"]) {
            self.pos += 4;
            let name = Name::simple(self.simple_name()?);
            self.expect_word("FROM")?;
            let from = self.role_grantee()?;
            return Ok(Command::Revoke {
                grant_option_for: false,
                privileges: Privileges::List(vec!["USAGE".into()]),
                on: GrantOn::Object {
                    signature: None,
                    object_type: ObjectType::AiModel,
                    name,
                },
                from,
                cascade: false,
            });
        }
        if self.peek_words(&["USAGE", "ON", "ML", "MODEL"]) {
            self.pos += 4;
            let name = self.name()?;
            self.expect_word("FROM")?;
            let from = self.role_grantee()?;
            return Ok(Command::Revoke {
                grant_option_for: false,
                privileges: Privileges::List(vec!["USAGE".into()]),
                on: GrantOn::Object {
                    signature: None,
                    object_type: ObjectType::MlModel,
                    name,
                },
                from,
                cascade: false,
            });
        }
        if self.eat_word("ROLE") {
            let role = self.simple_name()?;
            self.expect_word("FROM")?;
            let from = self.grantee()?;
            return Ok(Command::RevokeRole { role, from });
        }
        if self.peek_words(&["DATABASE", "ROLE"]) {
            return Err(unsupported("database roles", "2"));
        }
        let grant_option_for = self.eat_words(&["GRANT", "OPTION", "FOR"]);
        let privileges = self.privileges()?;
        self.expect_word("ON")?;
        let on = self.grant_on(true)?;
        self.expect_word("FROM")?;
        let from = self.role_grantee()?;
        let cascade = if self.eat_word("CASCADE") {
            true
        } else {
            self.eat_word("RESTRICT");
            false
        };
        Ok(Command::Revoke {
            grant_option_for,
            privileges,
            on,
            from,
            cascade,
        })
    }

    fn show(&mut self) -> Result<Command> {
        if self.peek_words(&["AI", "MODELS"]) {
            self.pos += 2;
            return Ok(Command::Show {
                kind: ShowKind::AiModels,
                history: false,
                like: None,
                scope: ShowIn::Current,
                page: ShowPage::default(),
            });
        }
        if self.peek_words(&["ML", "MODELS"]) {
            self.pos += 2;
            let scope = if self.eat_word("IN") {
                self.expect_word("SCHEMA")?;
                let name = self.name()?;
                if name.0.len() > 2 {
                    return Err(syntax("a schema name has one or two parts"));
                }
                ShowIn::Schema(name)
            } else {
                ShowIn::Current
            };
            let like = if self.eat_word("LIKE") {
                Some(self.string()?)
            } else {
                None
            };
            let mut page = ShowPage::default();
            if self.eat_words(&["STARTS", "WITH"]) {
                page.starts_with = Some(self.string()?);
            }
            if self.eat_word("LIMIT") {
                page.limit = Some(self.show_limit()?);
                if self.eat_word("FROM") {
                    page.from = Some(self.string()?);
                }
            }
            if !self.at_end() {
                return Err(self.unexpected("end of statement"));
            }
            return Ok(Command::Show {
                kind: ShowKind::MlModels,
                history: false,
                like,
                scope,
                page,
            });
        }
        if self.eat_word("WAPS") {
            self.expect_word("ON")?;
            let table = self.name()?;
            if !self.at_end() {
                return Err(self.unexpected("end of statement"));
            }
            return Ok(Command::ShowWaps { table });
        }
        let terse = self.eat_word("TERSE");
        if terse
            && !KINDS.iter().any(|(_, words, _)| self.peek_words(words))
            && !self.peek_words(&["COLUMNS"])
            && !self.peek_words(&["USER", "FUNCTIONS"])
            && !self.peek_word("INTEGRATIONS")
            && !self.peek_word("PIPES")
        {
            return Err(self.unexpected("object type"));
        }
        if self.eat_word("GRANTS") {
            let target = if self.eat_word("ON") {
                let on = self.grant_on(false)?;
                ShowGrants::On(on)
            } else if self.eat_word("TO") {
                if self.eat_word("ROLE") {
                    ShowGrants::ToRole(self.simple_name()?)
                } else if self.eat_word("USER") {
                    ShowGrants::ToUser(self.simple_name()?)
                } else {
                    return Err(self.unexpected("ROLE or USER"));
                }
            } else if self.eat_words(&["OF", "ROLE"]) {
                ShowGrants::OfRole(self.simple_name()?)
            } else {
                ShowGrants::Current
            };
            return Ok(Command::ShowGrants { target });
        }
        if self.eat_word("REGISTRATIONS") {
            return Ok(Command::ShowRegistrations);
        }
        if self.eat_word("LIMITS") {
            return Ok(Command::ShowLimits);
        }
        if self.eat_word("OPERATIONS") {
            let like = if self.eat_word("LIKE") {
                Some(self.string()?)
            } else {
                None
            };
            let id = if self.eat_word("ID") {
                self.expect_symbol("=")?;
                Some(self.string()?)
            } else {
                None
            };
            return Ok(Command::ShowOperations { like, id });
        }
        if self.eat_word("PARAMETERS") {
            let like = if self.eat_word("LIKE") {
                Some(self.string()?)
            } else {
                None
            };
            let scope = if self.eat_word("IN") {
                if self.eat_word("SESSION") {
                    ParamScope::Session
                } else if self.eat_word("ACCOUNT") {
                    ParamScope::Account
                } else if self.eat_word("USER") {
                    ParamScope::User(if self.at_end() {
                        None
                    } else {
                        Some(self.simple_name()?)
                    })
                } else if self.eat_word("WAREHOUSE") {
                    ParamScope::Warehouse(self.simple_name()?)
                } else if self.eat_word("DATABASE") {
                    ParamScope::Database(self.simple_name()?)
                } else if self.eat_word("SCHEMA") {
                    let n = self.name()?;
                    if n.0.len() > 2 {
                        return Err(syntax("a schema name has one or two parts"));
                    }
                    ParamScope::Schema(n)
                } else if self.eat_word("TABLE") {
                    ParamScope::Table(self.name()?)
                } else {
                    return Err(self.unexpected(
                        "SESSION, ACCOUNT, USER, WAREHOUSE, DATABASE, SCHEMA or TABLE",
                    ));
                }
            } else {
                ParamScope::Session
            };
            return Ok(Command::ShowParameters { like, scope });
        }
        if self.eat_words(&["POLICY", "REFERENCES"]) {
            self.expect_word("FOR")?;
            self.expect_word("POLICY")?;
            let policy = self.name()?;
            if !self.at_end() {
                return Err(self.unexpected("end of statement"));
            }
            return Ok(Command::ShowPolicyReferences { policy });
        }
        if self.eat_words(&["FUTURE", "GRANTS"]) {
            if self.eat_word("TO") {
                if self.peek_words(&["DATABASE", "ROLE"]) {
                    return Err(unsupported("database roles", "2"));
                }
                self.expect_word("ROLE")?;
                let role = self.simple_name()?;
                return Ok(Command::ShowGrants {
                    target: ShowGrants::FutureToRole(role),
                });
            }
            let container = self.container()?;
            return Ok(Command::ShowGrants {
                target: ShowGrants::Future(container),
            });
        }
        let kind = if self.eat_word("USERS") {
            ShowKind::Users
        } else if self.eat_word("ROLES") {
            ShowKind::Roles
        } else if self.eat_word("WAREHOUSES") {
            ShowKind::Warehouses
        } else if self.eat_words(&["RESOURCE", "MONITORS"]) {
            ShowKind::ResourceMonitors
        } else if self.eat_word("DATABASES") {
            ShowKind::Databases
        } else if self.eat_word("SCHEMAS") {
            ShowKind::Schemas
        } else if self.eat_word("TABLES") {
            ShowKind::Tables
        } else if self.eat_words(&["USER", "FUNCTIONS"]) {
            ShowKind::Functions
        } else if self.eat_word("SEQUENCES") {
            ShowKind::Sequences
        } else if self.eat_word("STAGES") {
            ShowKind::Stages
        } else if self.eat_words(&["FILE", "FORMATS"]) {
            ShowKind::FileFormats
        } else if self.eat_word("VIEWS") {
            ShowKind::Views
        } else if self.eat_word("COLUMNS") {
            ShowKind::Columns
        } else if self.eat_words(&["MASKING", "POLICIES"]) {
            ShowKind::MaskingPolicies
        } else if self.eat_words(&["ROW", "ACCESS", "POLICIES"]) {
            ShowKind::RowAccessPolicies
        } else if self.eat_word("TAGS") {
            ShowKind::Tags
        } else if self.eat_word("PIPES") {
            ShowKind::Pipes
        } else if self.eat_word("TASKS") {
            ShowKind::Tasks
        } else if self.eat_words(&["STORAGE", "INTEGRATIONS"]) || self.eat_word("INTEGRATIONS") {
            ShowKind::Integrations
        } else {
            let what = self
                .peek()
                .map(|t| self.sql[t.start..t.end].to_ascii_uppercase())
                .unwrap_or_default();
            return Err(unsupported(&format!("SHOW {what}"), "1A"));
        };
        let history = matches!(
            kind,
            ShowKind::Databases | ShowKind::Schemas | ShowKind::Tables
        ) && self.eat_word("HISTORY");
        let like = if self.eat_word("LIKE") {
            Some(self.string()?)
        } else {
            None
        };
        let scope = if self.eat_word("IN") {
            if matches!(kind, ShowKind::Users | ShowKind::Roles) {
                return Err(self.unexpected("end of statement"));
            }
            self.show_in(kind)?
        } else {
            ShowIn::Current
        };
        let mut page = ShowPage {
            terse,
            ..Default::default()
        };
        // SHOW COLUMNS には名前の列（`name`）がないので、Snowflakeと同じく受け付けない。
        if kind != ShowKind::Columns {
            if self.eat_words(&["STARTS", "WITH"]) {
                page.starts_with = Some(self.string()?);
            }
            if self.eat_word("LIMIT") {
                page.limit = Some(self.show_limit()?);
                if self.eat_word("FROM") {
                    page.from = Some(self.string()?);
                }
            }
        }
        if !self.at_end() {
            return Err(self.unexpected("end of statement"));
        }
        Ok(Command::Show {
            history,
            kind,
            like,
            scope,
            page,
        })
    }

    /// `IN ACCOUNT | DATABASE [d] | SCHEMA [s] | TABLE t | VIEW v`。名前を省いた場合は現在のものを使う
    /// （空の [`Name`]）。
    fn show_in(&mut self, kind: ShowKind) -> Result<ShowIn> {
        if self.eat_word("ACCOUNT") {
            return Ok(ShowIn::Account);
        }
        if self.eat_word("DATABASE") {
            let name = if self.at_end() {
                Name(Vec::new())
            } else {
                Name::simple(self.simple_name()?)
            };
            return Ok(ShowIn::Database(name));
        }
        if self.eat_word("SCHEMA") {
            let name = if self.at_end() {
                Name(Vec::new())
            } else {
                self.name()?
            };
            return Ok(ShowIn::Schema(name));
        }
        if kind == ShowKind::Columns {
            if self.eat_word("TABLE") {
                return Ok(ShowIn::Table(self.name()?));
            }
            if self.eat_word("VIEW") {
                return Ok(ShowIn::View(self.name()?));
            }
        }
        Err(self.unexpected("ACCOUNT, DATABASE or SCHEMA"))
    }

    fn describe(&mut self) -> Result<Command> {
        if self.peek_words(&["AI", "MODEL"]) {
            self.pos += 2;
            let name = Name::simple(self.simple_name()?);
            return Ok(Command::Describe {
                signature: None,
                object_type: ObjectType::AiModel,
                name,
            });
        }
        if self.peek_words(&["ML", "MODEL"]) {
            self.pos += 2;
            let name = self.name()?;
            return Ok(Command::Describe {
                signature: None,
                object_type: ObjectType::MlModel,
                name,
            });
        }
        let object_type = self.expect_kind()?;
        match object_type {
            ObjectType::Warehouse
            | ObjectType::Database
            | ObjectType::Schema
            | ObjectType::Table
            | ObjectType::View
            | ObjectType::MaskingPolicy
            | ObjectType::RowAccessPolicy
            | ObjectType::Stage
            | ObjectType::FileFormat
            | ObjectType::Sequence
            | ObjectType::Function
            | ObjectType::User
            | ObjectType::Tag
            | ObjectType::Pipe
            | ObjectType::StorageIntegration
            | ObjectType::MlModel => {}
            other => {
                return Err(unsupported(
                    &format!("DESCRIBE {}", kind_keyword(other)),
                    "1B",
                ));
            }
        }
        let name = self.name()?;
        if object_type == ObjectType::Table && self.eat_word("TYPE") {
            self.equals();
            if !self.eat_word("COLUMNS") {
                return Err(unsupported("DESCRIBE TABLE ... TYPE = STAGE", "1B"));
            }
        }
        Ok(Command::Describe {
            object_type,
            name,
            signature: self.function_types(object_type)?,
        })
    }

    /// `tag = 'value' [, tag = 'value' ...]`。
    fn tag_values(&mut self) -> Result<Vec<TagValue>> {
        let mut out = Vec::new();
        loop {
            let name = self.name()?;
            self.equals();
            let value = self.string()?;
            out.push(TagValue { name, value });
            if self.eat_symbol(",") {
                continue;
            }
            break;
        }
        Ok(out)
    }

    /// `tag [, tag ...]`。
    fn tag_names(&mut self) -> Result<Vec<Name>> {
        let mut out = vec![self.name()?];
        while self.eat_symbol(",") {
            out.push(self.name()?);
        }
        Ok(out)
    }

    fn truncate(&mut self) -> Result<Command> {
        self.eat_word("TABLE");
        let if_exists = self.eat_words(&["IF", "EXISTS"]);
        let name = self.name()?;
        Ok(Command::Truncate { if_exists, name })
    }
}

/// 種類のSQLの語。
pub fn kind_keyword(kind: ObjectType) -> &'static str {
    crate::names::object_kind(kind).keyword()
}

/// 改名の新しい名前に足りない前の部分を、元の名前から補う（`ALTER TABLE d.s.t RENAME TO u` は `d.s.u`）。
/// 元の名前も短ければ、そのまま（セッションの文脈で解く）。
fn qualify_like(new_name: Name, source: &Name) -> Name {
    let missing = source.0.len().saturating_sub(new_name.0.len());
    if missing == 0 {
        return new_name;
    }
    let mut parts = source.0[..missing].to_vec();
    parts.extend(new_name.0);
    Name(parts)
}

/// Task の SCHEDULE は 1 以上の整数の分間隔だけ（独自の cron 式や秒・時間は受け付けない）。
fn parse_task_schedule(raw: &str) -> Result<u32> {
    let mut parts = raw.split_whitespace();
    let number = parts.next().ok_or_else(|| {
        Error::new(
            ErrorCode::InvalidParameterValue,
            "Task SCHEDULE must be '<n> MINUTE[S]' with a positive integer.",
        )
    })?;
    let unit = parts.next().ok_or_else(|| {
        Error::new(
            ErrorCode::InvalidParameterValue,
            "Task SCHEDULE must be '<n> MINUTE[S]' with a positive integer.",
        )
    })?;
    if parts.next().is_some()
        || !number.bytes().all(|b| b.is_ascii_digit())
        || !(unit.eq_ignore_ascii_case("MINUTE") || unit.eq_ignore_ascii_case("MINUTES"))
    {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "Task SCHEDULE must be '<n> MINUTE[S]' with a positive integer.",
        ));
    }
    let minutes = number.parse::<u32>().map_err(|_| {
        Error::new(
            ErrorCode::InvalidParameterValue,
            "Task SCHEDULE interval is out of range.",
        )
    })?;
    if minutes == 0 {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "Task SCHEDULE interval must be at least one minute.",
        ));
    }
    Ok(minutes)
}

/// Pipe の本文は単一の `COPY INTO <table> FROM @<named stage> ...` で FORCE を含まない。
fn validate_pipe_body(body: &str) -> Result<()> {
    let analysis = crate::parse(body)?;
    let crate::analyze::Statement::Command(shirokuma_contracts::command::Command::CopyInto {
        spec,
    }) = &analysis.statement
    else {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "A pipe body must be a single COPY INTO table FROM @stage statement.",
        ));
    };
    if spec.stage_kind != StageKind::Named {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "A pipe must read from a named stage.",
        ));
    }
    if spec.force {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "FORCE is not allowed in a pipe definition.",
        ));
    }
    if spec.format.is_none() && spec.options.is_empty() {
        // Stage default format is used.
    }
    Ok(())
}

/// Task の本文は単一の INSERT ... SELECT または INSERT ... VALUES だけ。
fn validate_task_body(body: &str) -> Result<()> {
    let analysis = crate::parse(body)?;
    if analysis.route != shirokuma_contracts::capability::Route::Warehouse {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "A task body must be a single INSERT statement.",
        ));
    }
    if !analysis.is_insert_select() && !analysis.is_insert_values() {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "A task body must be INSERT INTO ... SELECT or INSERT INTO ... VALUES.",
        ));
    }
    Ok(())
}
