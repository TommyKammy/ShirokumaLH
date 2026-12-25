//! エラーコード（仕様書 §10.3）。
//!
//! `code` はShirokumaLHのエラーコードで、コアで定義する。HTTPステータスとの対応はcontractsで決める。

use alloc::format;
use alloc::string::String;
use core::fmt;

/// ShirokumaLHのエラーコード。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ErrorCode {
    SyntaxError,
    ObjectNotFound,
    ObjectAlreadyExists,
    InsufficientPrivileges,
    NoCurrentDatabase,
    NoCurrentSchema,
    NoCurrentWarehouse,
    WarehouseSuspended,
    WarehouseSizeNotAvailable,
    StatementTimeout,
    QueueTimeout,
    QueryCancelled,
    TimeTravelDataNotAvailable,
    NumericValueOutOfRange,
    PolicyViolation,
    CommitConflict,
    OperationIdConflict,
    OperationOutcomeUnknown,
    OperationIdExpired,
    OperationIdClockSkew,
    FeatureNotSupported,
    CatalogVersionChanged,
    // 以下は計画02で加えたもの（仕様書 §10.3 に追記）
    InvalidPrivilege,
    RoleGrantCycle,
    DependentGrantsExist,
    CurrentGrantsExist,
    LastAccountadmin,
    SystemObjectProtected,
    ObjectHasDependents,
    InvalidState,
    InvalidParameterValue,
    SequenceExhausted,
    RegistrationLimitReached,
    // 計画03で加えたもの
    InvalidValueForType,
    // 計画07で加えたもの
    AuthorizationUnavailable,
    // 計画1A-03で加えたもの
    ResourceLimitExceeded,
    InternalError,
    // 計画2-20で加えたもの（AI・ML・ベクトル）
    AiUnavailable,
    AiDataScopeViolation,
    AiResponseInvalid,
    VectorDimensionMismatch,
}

impl ErrorCode {
    /// すべてのエラーコード。
    pub const ALL: &'static [ErrorCode] = &[
        ErrorCode::SyntaxError,
        ErrorCode::ObjectNotFound,
        ErrorCode::ObjectAlreadyExists,
        ErrorCode::InsufficientPrivileges,
        ErrorCode::NoCurrentDatabase,
        ErrorCode::NoCurrentSchema,
        ErrorCode::NoCurrentWarehouse,
        ErrorCode::WarehouseSuspended,
        ErrorCode::WarehouseSizeNotAvailable,
        ErrorCode::StatementTimeout,
        ErrorCode::QueueTimeout,
        ErrorCode::QueryCancelled,
        ErrorCode::TimeTravelDataNotAvailable,
        ErrorCode::NumericValueOutOfRange,
        ErrorCode::PolicyViolation,
        ErrorCode::CommitConflict,
        ErrorCode::OperationIdConflict,
        ErrorCode::OperationOutcomeUnknown,
        ErrorCode::OperationIdExpired,
        ErrorCode::OperationIdClockSkew,
        ErrorCode::FeatureNotSupported,
        ErrorCode::CatalogVersionChanged,
        ErrorCode::InvalidPrivilege,
        ErrorCode::RoleGrantCycle,
        ErrorCode::DependentGrantsExist,
        ErrorCode::CurrentGrantsExist,
        ErrorCode::LastAccountadmin,
        ErrorCode::SystemObjectProtected,
        ErrorCode::ObjectHasDependents,
        ErrorCode::InvalidState,
        ErrorCode::InvalidParameterValue,
        ErrorCode::SequenceExhausted,
        ErrorCode::RegistrationLimitReached,
        ErrorCode::InvalidValueForType,
        ErrorCode::AuthorizationUnavailable,
        ErrorCode::ResourceLimitExceeded,
        ErrorCode::InternalError,
        ErrorCode::AiUnavailable,
        ErrorCode::AiDataScopeViolation,
        ErrorCode::AiResponseInvalid,
        ErrorCode::VectorDimensionMismatch,
    ];

    /// 応答の `code` に入れる名前。
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::SyntaxError => "SYNTAX_ERROR",
            ErrorCode::ObjectNotFound => "OBJECT_NOT_FOUND",
            ErrorCode::ObjectAlreadyExists => "OBJECT_ALREADY_EXISTS",
            ErrorCode::InsufficientPrivileges => "INSUFFICIENT_PRIVILEGES",
            ErrorCode::NoCurrentDatabase => "NO_CURRENT_DATABASE",
            ErrorCode::NoCurrentSchema => "NO_CURRENT_SCHEMA",
            ErrorCode::NoCurrentWarehouse => "NO_CURRENT_WAREHOUSE",
            ErrorCode::WarehouseSuspended => "WAREHOUSE_SUSPENDED",
            ErrorCode::WarehouseSizeNotAvailable => "WAREHOUSE_SIZE_NOT_AVAILABLE",
            ErrorCode::StatementTimeout => "STATEMENT_TIMEOUT",
            ErrorCode::QueueTimeout => "QUEUE_TIMEOUT",
            ErrorCode::QueryCancelled => "QUERY_CANCELLED",
            ErrorCode::TimeTravelDataNotAvailable => "TIME_TRAVEL_DATA_NOT_AVAILABLE",
            ErrorCode::NumericValueOutOfRange => "NUMERIC_VALUE_OUT_OF_RANGE",
            ErrorCode::PolicyViolation => "POLICY_VIOLATION",
            ErrorCode::CommitConflict => "COMMIT_CONFLICT",
            ErrorCode::OperationIdConflict => "OPERATION_ID_CONFLICT",
            ErrorCode::OperationOutcomeUnknown => "OPERATION_OUTCOME_UNKNOWN",
            ErrorCode::OperationIdExpired => "OPERATION_ID_EXPIRED",
            ErrorCode::OperationIdClockSkew => "OPERATION_ID_CLOCK_SKEW",
            ErrorCode::FeatureNotSupported => "FEATURE_NOT_SUPPORTED",
            ErrorCode::CatalogVersionChanged => "CATALOG_VERSION_CHANGED",
            ErrorCode::InvalidPrivilege => "INVALID_PRIVILEGE",
            ErrorCode::RoleGrantCycle => "ROLE_GRANT_CYCLE",
            ErrorCode::DependentGrantsExist => "DEPENDENT_GRANTS_EXIST",
            ErrorCode::CurrentGrantsExist => "CURRENT_GRANTS_EXIST",
            ErrorCode::LastAccountadmin => "LAST_ACCOUNTADMIN",
            ErrorCode::SystemObjectProtected => "SYSTEM_OBJECT_PROTECTED",
            ErrorCode::ObjectHasDependents => "OBJECT_HAS_DEPENDENTS",
            ErrorCode::InvalidState => "INVALID_STATE",
            ErrorCode::InvalidParameterValue => "INVALID_PARAMETER_VALUE",
            ErrorCode::SequenceExhausted => "SEQUENCE_EXHAUSTED",
            ErrorCode::RegistrationLimitReached => "REGISTRATION_LIMIT_REACHED",
            ErrorCode::InvalidValueForType => "INVALID_VALUE_FOR_TYPE",
            ErrorCode::AuthorizationUnavailable => "AUTHORIZATION_UNAVAILABLE",
            ErrorCode::ResourceLimitExceeded => "RESOURCE_LIMIT_EXCEEDED",
            ErrorCode::InternalError => "INTERNAL_ERROR",
            ErrorCode::AiUnavailable => "AI_UNAVAILABLE",
            ErrorCode::AiDataScopeViolation => "AI_DATA_SCOPE_VIOLATION",
            ErrorCode::AiResponseInvalid => "AI_RESPONSE_INVALID",
            ErrorCode::VectorDimensionMismatch => "VECTOR_DIMENSION_MISMATCH",
        }
    }

    /// SQLSTATE。
    pub const fn sqlstate(self) -> &'static str {
        match self {
            ErrorCode::SyntaxError => "42000",
            ErrorCode::ObjectNotFound => "42S02",
            ErrorCode::ObjectAlreadyExists => "42710",
            ErrorCode::InsufficientPrivileges => "42501",
            ErrorCode::NoCurrentDatabase | ErrorCode::NoCurrentSchema => "22000",
            ErrorCode::NoCurrentWarehouse | ErrorCode::WarehouseSuspended => "57P03",
            ErrorCode::WarehouseSizeNotAvailable | ErrorCode::FeatureNotSupported => "0A000",
            ErrorCode::StatementTimeout | ErrorCode::QueueTimeout | ErrorCode::QueryCancelled => {
                "57014"
            }
            ErrorCode::TimeTravelDataNotAvailable | ErrorCode::PolicyViolation => "22000",
            ErrorCode::NumericValueOutOfRange => "22003",
            ErrorCode::CommitConflict | ErrorCode::CatalogVersionChanged => "40001",
            ErrorCode::OperationOutcomeUnknown => "40003",
            ErrorCode::OperationIdConflict
            | ErrorCode::OperationIdExpired
            | ErrorCode::OperationIdClockSkew
            | ErrorCode::InvalidParameterValue => "22023",
            ErrorCode::SequenceExhausted => "2200H",
            ErrorCode::InvalidPrivilege | ErrorCode::RoleGrantCycle => "0LP01",
            ErrorCode::DependentGrantsExist
            | ErrorCode::CurrentGrantsExist
            | ErrorCode::ObjectHasDependents => "2BP01",
            ErrorCode::LastAccountadmin
            | ErrorCode::SystemObjectProtected
            | ErrorCode::InvalidState => "55000",
            ErrorCode::RegistrationLimitReached => "53400",
            ErrorCode::InvalidValueForType => "22018",
            // 接続の失敗（権限の正本と通信できない。推測で許可しない。仕様書 §4.3の13）
            ErrorCode::AuthorizationUnavailable => "08006",
            // 資源の不足（費用の上限。仕様書 §6.4）
            ErrorCode::ResourceLimitExceeded => "53000",
            ErrorCode::InternalError => "XX000",
            ErrorCode::AiUnavailable => "08006",
            ErrorCode::AiDataScopeViolation => "42501",
            ErrorCode::AiResponseInvalid => "22000",
            ErrorCode::VectorDimensionMismatch => "22023",
        }
    }

    /// クライアントがそのまま再試行してよいか。
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            ErrorCode::CommitConflict | ErrorCode::CatalogVersionChanged
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// コアのエラー。`query_id` は呼び出し側が付ける。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Error {
            code,
            message: message.into(),
        }
    }

    /// 存在しないオブジェクトと権限のないオブジェクトに共通のエラー（仕様書 §1の5、§10.3）。
    pub fn not_found(name: &str) -> Self {
        Error::new(
            ErrorCode::ObjectNotFound,
            format!("Object '{name}' does not exist or not authorized."),
        )
    }

    pub fn already_exists(name: &str) -> Self {
        Error::new(
            ErrorCode::ObjectAlreadyExists,
            format!("Object '{name}' already exists."),
        )
    }

    /// 存在を知っているオブジェクトに対して、権限が足りない場合だけに使う。
    pub fn insufficient(action: &str, name: &str) -> Self {
        Error::new(
            ErrorCode::InsufficientPrivileges,
            format!("Insufficient privileges to {action} '{name}'."),
        )
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Error::new(ErrorCode::InternalError, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.code,
            self.code.sqlstate(),
            self.message
        )
    }
}

pub type Result<T> = core::result::Result<T, Error>;
