//! エラーコードと HTTP ステータスの対応（仕様書 §10.3）。
use shirokuma_contracts::status::http_status;
use shirokuma_core::error::ErrorCode;

#[test]
fn ai_ml_vector_error_codes_map_to_specified_http_status() {
    assert_eq!(http_status(ErrorCode::AiUnavailable), 503);
    assert_eq!(http_status(ErrorCode::AiDataScopeViolation), 403);
    assert_eq!(http_status(ErrorCode::AiResponseInvalid), 502);
    assert_eq!(http_status(ErrorCode::VectorDimensionMismatch), 400);
    // 既存の対応に回帰がないこと。
    assert_eq!(http_status(ErrorCode::InsufficientPrivileges), 403);
    assert_eq!(http_status(ErrorCode::InvalidParameterValue), 400);
    assert_eq!(http_status(ErrorCode::AuthorizationUnavailable), 503);
    assert_eq!(http_status(ErrorCode::ResourceLimitExceeded), 429);
}

#[test]
fn every_error_code_has_a_nonzero_http_status() {
    for code in ErrorCode::ALL {
        assert_ne!(http_status(*code), 0, "{code}");
    }
}
