//! エラーコードとHTTPステータスの対応（仕様書 §10.3）。サーバーとエッジで同じ対応を使う。

use shirokuma_core::ErrorCode;

/// エラーコードに対応するHTTPステータス。
pub const fn http_status(code: ErrorCode) -> u16 {
    match code {
        ErrorCode::SyntaxError
        | ErrorCode::NumericValueOutOfRange
        | ErrorCode::InvalidValueForType
        | ErrorCode::TimeTravelDataNotAvailable
        | ErrorCode::InvalidParameterValue
        | ErrorCode::SequenceExhausted
        | ErrorCode::InvalidPrivilege
        | ErrorCode::NoCurrentDatabase
        | ErrorCode::NoCurrentSchema
        | ErrorCode::NoCurrentWarehouse => 400,
        ErrorCode::InsufficientPrivileges => 403,
        ErrorCode::ObjectNotFound => 404,
        ErrorCode::ObjectAlreadyExists
        | ErrorCode::CommitConflict
        | ErrorCode::CatalogVersionChanged
        | ErrorCode::OperationIdConflict
        | ErrorCode::RoleGrantCycle
        | ErrorCode::DependentGrantsExist
        | ErrorCode::CurrentGrantsExist
        | ErrorCode::ObjectHasDependents
        | ErrorCode::LastAccountadmin
        | ErrorCode::SystemObjectProtected
        | ErrorCode::InvalidState => 409,
        ErrorCode::PolicyViolation => 422,
        ErrorCode::RegistrationLimitReached | ErrorCode::ResourceLimitExceeded => 429,
        ErrorCode::FeatureNotSupported | ErrorCode::WarehouseSizeNotAvailable => 501,
        ErrorCode::WarehouseSuspended | ErrorCode::AuthorizationUnavailable => 503,
        ErrorCode::AiUnavailable => 503,
        ErrorCode::AiDataScopeViolation => 403,
        ErrorCode::AiResponseInvalid => 502,
        ErrorCode::VectorDimensionMismatch => 400,
        ErrorCode::StatementTimeout | ErrorCode::QueueTimeout => 504,
        ErrorCode::QueryCancelled => 499,
        _ => 500,
    }
}
