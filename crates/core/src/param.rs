//! パラメータ（仕様書 §5.2、§5.3）。

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};

use crate::error::{Error, ErrorCode, Result};

/// パラメータ。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Param {
    Timezone,
    WeekStart,
    WeekOfYearPolicy,
    StatementTimeoutInSeconds,
    StatementQueuedTimeoutInSeconds,
    QueryTag,
    QuotedIdentifiersIgnoreCase,
    DateInputFormat,
    DateOutputFormat,
    TimestampInputFormat,
    TimestampOutputFormat,
    BinaryInputFormat,
    BinaryOutputFormat,
    RowsPerResultset,
    UseCachedResult,
    DataRetentionTimeInDays,
    MaxDataExtensionTimeInDays,
    AiEnabled,
    AiDataScope,
    AiRowErrorMode,
}

/// パラメータの値。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ParamValue {
    Bool(bool),
    Int(i64),
    Str(String),
}

/// パラメータを設定できる場所。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParamLevel {
    Account,
    User,
    Session,
    Warehouse,
    Database,
    Schema,
    Table,
}

/// パラメータの種類（優先順位の決まり方。仕様書 §5.2）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParamClass {
    /// セッション > ユーザー > アカウント > 既定値。
    Session,
    /// セッションのパラメータで、ウェアハウスにも設定でき、小さい方を使う。
    SessionAndWarehouse,
    /// テーブル > スキーマ > データベース > アカウント > 既定値。
    Object,
    /// アカウント限定。下位（ユーザー・セッション）の値で上書きできない。
    Account,
}

/// パラメータを持つ場所の値の集まり。
pub type Params = BTreeMap<Param, ParamValue>;

impl Param {
    pub const ALL: &'static [Param] = &[
        Param::Timezone,
        Param::WeekStart,
        Param::WeekOfYearPolicy,
        Param::StatementTimeoutInSeconds,
        Param::StatementQueuedTimeoutInSeconds,
        Param::QueryTag,
        Param::QuotedIdentifiersIgnoreCase,
        Param::DateInputFormat,
        Param::DateOutputFormat,
        Param::TimestampInputFormat,
        Param::TimestampOutputFormat,
        Param::BinaryInputFormat,
        Param::BinaryOutputFormat,
        Param::RowsPerResultset,
        Param::AiEnabled,
        Param::AiDataScope,
        Param::AiRowErrorMode,
        Param::UseCachedResult,
        Param::DataRetentionTimeInDays,
        Param::MaxDataExtensionTimeInDays,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Param::Timezone => "TIMEZONE",
            Param::WeekStart => "WEEK_START",
            Param::WeekOfYearPolicy => "WEEK_OF_YEAR_POLICY",
            Param::StatementTimeoutInSeconds => "STATEMENT_TIMEOUT_IN_SECONDS",
            Param::StatementQueuedTimeoutInSeconds => "STATEMENT_QUEUED_TIMEOUT_IN_SECONDS",
            Param::QueryTag => "QUERY_TAG",
            Param::QuotedIdentifiersIgnoreCase => "QUOTED_IDENTIFIERS_IGNORE_CASE",
            Param::DateInputFormat => "DATE_INPUT_FORMAT",
            Param::DateOutputFormat => "DATE_OUTPUT_FORMAT",
            Param::TimestampInputFormat => "TIMESTAMP_INPUT_FORMAT",
            Param::TimestampOutputFormat => "TIMESTAMP_OUTPUT_FORMAT",
            Param::BinaryInputFormat => "BINARY_INPUT_FORMAT",
            Param::BinaryOutputFormat => "BINARY_OUTPUT_FORMAT",
            Param::RowsPerResultset => "ROWS_PER_RESULTSET",
            Param::UseCachedResult => "USE_CACHED_RESULT",
            Param::DataRetentionTimeInDays => "DATA_RETENTION_TIME_IN_DAYS",
            Param::MaxDataExtensionTimeInDays => "MAX_DATA_EXTENSION_TIME_IN_DAYS",
            Param::AiEnabled => "AI_ENABLED",
            Param::AiDataScope => "AI_DATA_SCOPE",
            Param::AiRowErrorMode => "AI_ROW_ERROR_MODE",
        }
    }

    /// 名前から引く（大文字・小文字を区別しない）。
    pub fn from_name(name: &str) -> Option<Param> {
        Param::ALL
            .iter()
            .copied()
            .find(|p| p.name().eq_ignore_ascii_case(name))
    }

    pub const fn class(self) -> ParamClass {
        match self {
            Param::StatementTimeoutInSeconds | Param::StatementQueuedTimeoutInSeconds => {
                ParamClass::SessionAndWarehouse
            }
            Param::DataRetentionTimeInDays | Param::MaxDataExtensionTimeInDays => {
                ParamClass::Object
            }
            Param::AiEnabled | Param::AiDataScope => ParamClass::Account,
            _ => ParamClass::Session,
        }
    }

    /// 既定値。
    pub fn default_value(self) -> ParamValue {
        match self {
            Param::WeekStart | Param::WeekOfYearPolicy => ParamValue::Int(0),
            Param::Timezone => ParamValue::Str("UTC".to_string()),
            Param::StatementTimeoutInSeconds => ParamValue::Int(172_800),
            Param::StatementQueuedTimeoutInSeconds => ParamValue::Int(0),
            Param::QueryTag => ParamValue::Str(String::new()),
            Param::QuotedIdentifiersIgnoreCase => ParamValue::Bool(false),
            Param::DateInputFormat | Param::TimestampInputFormat => {
                ParamValue::Str("AUTO".to_string())
            }
            Param::DateOutputFormat => ParamValue::Str("YYYY-MM-DD".to_string()),
            Param::TimestampOutputFormat => {
                ParamValue::Str("YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM".to_string())
            }
            Param::BinaryInputFormat | Param::BinaryOutputFormat => {
                ParamValue::Str("HEX".to_string())
            }
            Param::RowsPerResultset => ParamValue::Int(0),
            Param::UseCachedResult => ParamValue::Bool(true),
            Param::DataRetentionTimeInDays => ParamValue::Int(1),
            Param::MaxDataExtensionTimeInDays => ParamValue::Int(14),
            Param::AiEnabled => ParamValue::Bool(false),
            Param::AiDataScope => ParamValue::Str("METADATA_ONLY".to_string()),
            Param::AiRowErrorMode => ParamValue::Str("ERROR".to_string()),
        }
    }

    /// その場所に設定できるか。
    pub fn allowed_at(self, level: ParamLevel) -> bool {
        match self.class() {
            ParamClass::Session => matches!(
                level,
                ParamLevel::Account | ParamLevel::User | ParamLevel::Session
            ),
            ParamClass::SessionAndWarehouse => matches!(
                level,
                ParamLevel::Account
                    | ParamLevel::User
                    | ParamLevel::Session
                    | ParamLevel::Warehouse
            ),
            ParamClass::Object => matches!(
                level,
                ParamLevel::Account | ParamLevel::Database | ParamLevel::Schema | ParamLevel::Table
            ),
            ParamClass::Account => matches!(level, ParamLevel::Account),
        }
    }

    /// 値の型と範囲を検査する。
    pub fn validate(self, level: ParamLevel, value: &ParamValue) -> Result<()> {
        let invalid = |why: &str| {
            Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!("Invalid value for parameter {}: {why}.", self.name()),
            ))
        };
        if !self.allowed_at(level) {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!("Parameter {} cannot be set at this level.", self.name()),
            ));
        }
        match (self.default_value(), value) {
            (ParamValue::Bool(_), ParamValue::Bool(_)) => Ok(()),
            (ParamValue::Str(_), ParamValue::Str(s)) => match self {
                Param::AiDataScope if !matches!(s.as_str(), "METADATA_ONLY" | "MASKED_DATA") => {
                    invalid("must be METADATA_ONLY or MASKED_DATA")
                }
                Param::AiRowErrorMode if !matches!(s.as_str(), "ERROR" | "NULL") => {
                    invalid("must be ERROR or NULL")
                }
                _ => Ok(()),
            },
            (ParamValue::Int(_), ParamValue::Int(n)) => {
                let n = *n;
                match self {
                    Param::WeekStart if !(0..=7).contains(&n) => invalid("expected 0..7"),
                    Param::WeekOfYearPolicy if !(0..=1).contains(&n) => invalid("expected 0 or 1"),
                    Param::DataRetentionTimeInDays if !(0..=90).contains(&n) => {
                        invalid("must be between 0 and 90")
                    }
                    Param::MaxDataExtensionTimeInDays if !(0..=90).contains(&n) => {
                        invalid("must be between 0 and 90")
                    }
                    _ if n < 0 => invalid("must not be negative"),
                    _ => Ok(()),
                }
            }
            _ => invalid("wrong type"),
        }
    }
}

/// セッションのパラメータの値を決める: セッション > ユーザー > アカウント > 既定値。
pub fn resolve_session(
    param: Param,
    session: &Params,
    user: &Params,
    account: &Params,
) -> ParamValue {
    if param.class() == ParamClass::Account {
        return account
            .get(&param)
            .cloned()
            .unwrap_or_else(|| param.default_value());
    }
    session
        .get(&param)
        .or_else(|| user.get(&param))
        .or_else(|| account.get(&param))
        .cloned()
        .unwrap_or_else(|| param.default_value())
}

/// [`resolve_session`] と同じ順で値を決め、どこで決まったか（既定値なら `None`）も返す（`SHOW PARAMETERS`）。
pub fn resolve_session_entry(
    param: Param,
    session: &Params,
    user: &Params,
    account: &Params,
) -> (ParamValue, Option<ParamLevel>) {
    if param.class() == ParamClass::Account {
        return account
            .get(&param)
            .map(|v| (v.clone(), Some(ParamLevel::Account)))
            .unwrap_or_else(|| (param.default_value(), None));
    }
    [
        (session, ParamLevel::Session),
        (user, ParamLevel::User),
        (account, ParamLevel::Account),
    ]
    .into_iter()
    .find_map(|(ps, level)| ps.get(&param).map(|v| (v.clone(), Some(level))))
    .unwrap_or_else(|| (param.default_value(), None))
}

/// [`resolve_object`] と同じ順で値を決め、どこで決まったか（既定値なら `None`）も返す。
/// `chain` は近い順（テーブル、スキーマ、データベース）とその場所。
pub fn resolve_object_entry(
    param: Param,
    chain: &[(&Params, ParamLevel)],
    account: &Params,
) -> (ParamValue, Option<ParamLevel>) {
    if param.class() == ParamClass::Account {
        return account
            .get(&param)
            .map(|v| (v.clone(), Some(ParamLevel::Account)))
            .unwrap_or_else(|| (param.default_value(), None));
    }
    chain
        .iter()
        .copied()
        .chain(core::iter::once((account, ParamLevel::Account)))
        .find_map(|(ps, level)| ps.get(&param).map(|v| (v.clone(), Some(level))))
        .unwrap_or_else(|| (param.default_value(), None))
}

impl ParamLevel {
    /// `SHOW PARAMETERS` の `level` 列の値。
    pub const fn name(self) -> &'static str {
        match self {
            ParamLevel::Account => "ACCOUNT",
            ParamLevel::User => "USER",
            ParamLevel::Session => "SESSION",
            ParamLevel::Warehouse => "WAREHOUSE",
            ParamLevel::Database => "DATABASE",
            ParamLevel::Schema => "SCHEMA",
            ParamLevel::Table => "TABLE",
        }
    }
}

impl ParamValue {
    /// `SHOW PARAMETERS` の `value` 列の表記（Snowflakeと同じく文字列にする）。
    pub fn display(&self) -> String {
        match self {
            ParamValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            ParamValue::Int(n) => n.to_string(),
            ParamValue::Str(s) => s.clone(),
        }
    }

    /// `SHOW PARAMETERS` の `type` 列の値。
    pub const fn type_name(&self) -> &'static str {
        match self {
            ParamValue::Bool(_) => "BOOLEAN",
            ParamValue::Int(_) => "NUMBER",
            ParamValue::Str(_) => "STRING",
        }
    }
}

/// オブジェクトのパラメータの値を決める。`chain` は近い順（テーブル、スキーマ、データベース）。
pub fn resolve_object(param: Param, chain: &[&Params], account: &Params) -> ParamValue {
    if param.class() == ParamClass::Account {
        return account
            .get(&param)
            .cloned()
            .unwrap_or_else(|| param.default_value());
    }
    chain
        .iter()
        .find_map(|p| p.get(&param))
        .or_else(|| account.get(&param))
        .cloned()
        .unwrap_or_else(|| param.default_value())
}

/// ウェアハウスとセッションの両方に値がある時間の上限は、小さい方を使う。0は「無制限」。
pub fn min_timeout(session_value: i64, warehouse_value: Option<i64>) -> i64 {
    match warehouse_value {
        None => session_value,
        Some(w) if session_value == 0 => w,
        Some(0) => session_value,
        Some(w) => session_value.min(w),
    }
}
