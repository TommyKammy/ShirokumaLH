//! エンジンのエラー。コード（仕様書 §10.3）はコアのものを使う。

use std::fmt;

use datafusion::arrow::error::ArrowError;
use datafusion::error::DataFusionError;
pub use shirokuma_core::ErrorCode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub code: ErrorCode,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, EngineError>;

impl EngineError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        EngineError {
            code,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InternalError, message)
    }

    pub fn syntax(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SyntaxError, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::FeatureNotSupported, message)
    }
}

impl fmt::Display for EngineError {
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

impl std::error::Error for EngineError {}

fn is_overflow(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("overflow")
        || m.contains("out of range")
        || m.contains("cannot be represented")
        || m.contains("too large to store in a decimal")
        || m.contains("too small to store in a decimal")
}

impl From<ArrowError> for EngineError {
    fn from(e: ArrowError) -> Self {
        match &e {
            ArrowError::ArithmeticOverflow(_) => {
                Self::new(ErrorCode::NumericValueOutOfRange, e.to_string())
            }
            ArrowError::DivideByZero => {
                Self::new(ErrorCode::NumericValueOutOfRange, "Division by zero")
            }
            ArrowError::CastError(m)
            | ArrowError::ComputeError(m)
            | ArrowError::InvalidArgumentError(m)
                if is_overflow(m) =>
            {
                Self::new(ErrorCode::NumericValueOutOfRange, e.to_string())
            }
            // 型に変換できない値（INSERT の 'abc' → BIGINT など）。
            ArrowError::CastError(_) | ArrowError::ParseError(_) => {
                Self::new(ErrorCode::InvalidValueForType, e.to_string())
            }
            _ => Self::internal(e.to_string()),
        }
    }
}

impl From<DataFusionError> for EngineError {
    fn from(e: DataFusionError) -> Self {
        match e.find_root() {
            DataFusionError::External(e) => match e.downcast_ref::<EngineError>() {
                Some(engine) => engine.clone(),
                None => Self::internal(e.to_string()),
            },
            DataFusionError::ArrowError(a, _) => EngineError::from(clone_arrow(a)),
            DataFusionError::SQL(p, _) => Self::syntax(p.to_string()),
            DataFusionError::Plan(m) if m.contains("not found") || m.contains("No field named") => {
                Self::new(ErrorCode::ObjectNotFound, m.clone())
            }
            DataFusionError::Plan(m) => Self::syntax(m.clone()),
            // 存在しない列など（Snowflakeでは "invalid identifier" のコンパイルエラー）。
            DataFusionError::SchemaError(e, _) => Self::syntax(e.to_string()),
            DataFusionError::NotImplemented(m) => Self::unsupported(m.clone()),
            DataFusionError::Execution(m) if is_overflow(m) => {
                Self::new(ErrorCode::NumericValueOutOfRange, m.clone())
            }
            DataFusionError::Execution(m)
                if m.contains("Invalid JSON value") || m.contains("Invalid variant") =>
            {
                Self::new(ErrorCode::InvalidValueForType, m.clone())
            }
            DataFusionError::Execution(m) if m.contains("FLATTEN result exceeds") => {
                Self::new(ErrorCode::ResourceLimitExceeded, m.clone())
            }
            root => Self::internal(root.to_string()),
        }
    }
}

fn clone_arrow(e: &ArrowError) -> ArrowError {
    match e {
        ArrowError::ArithmeticOverflow(m) => ArrowError::ArithmeticOverflow(m.clone()),
        ArrowError::DivideByZero => ArrowError::DivideByZero,
        ArrowError::CastError(m) => ArrowError::CastError(m.clone()),
        ArrowError::ParseError(m) => ArrowError::ParseError(m.clone()),
        ArrowError::ComputeError(m) => ArrowError::ComputeError(m.clone()),
        ArrowError::InvalidArgumentError(m) => ArrowError::InvalidArgumentError(m.clone()),
        other => ArrowError::ExternalError(other.to_string().into()),
    }
}

impl From<iceberg::Error> for EngineError {
    fn from(e: iceberg::Error) -> Self {
        use iceberg::ErrorKind as K;
        let code = match e.kind() {
            K::CatalogCommitConflicts => ErrorCode::CommitConflict,
            K::TableNotFound | K::NamespaceNotFound => ErrorCode::ObjectNotFound,
            K::TableAlreadyExists | K::NamespaceAlreadyExists => ErrorCode::ObjectAlreadyExists,
            K::FeatureUnsupported => ErrorCode::FeatureNotSupported,
            _ => ErrorCode::InternalError,
        };
        Self::new(code, e.to_string())
    }
}

impl From<reqwest::Error> for EngineError {
    fn from(e: reqwest::Error) -> Self {
        Self::internal(format!("catalog request failed: {e}"))
    }
}

impl From<serde_json::Error> for EngineError {
    fn from(e: serde_json::Error) -> Self {
        Self::internal(format!("JSON error: {e}"))
    }
}
