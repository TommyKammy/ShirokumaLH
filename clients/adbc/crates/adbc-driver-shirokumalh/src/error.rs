// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::os::raw::c_char;

use adbc_core::error::{Error, Status};
use serde_json::Value;

fn set_sqlstate(error: &mut Error, sqlstate: Option<&str>) {
    let Some(text) = sqlstate else { return };
    let bytes = text.as_bytes();
    if bytes.len() != 5 || !bytes.iter().all(u8::is_ascii_alphanumeric) {
        return;
    }
    for (slot, byte) in error.sqlstate.iter_mut().zip(bytes) {
        *slot = *byte as c_char;
    }
}

fn status_for(code: &str, http: u16) -> Status {
    match code {
        "QUERY_CANCELLED" => Status::Cancelled,
        "STATEMENT_TIMEOUT" | "QUEUE_TIMEOUT" => Status::Timeout,
        "INSUFFICIENT_PRIVILEGES" | "AI_DATA_SCOPE_VIOLATION" => Status::Unauthorized,
        "invalid_token" | "UNAUTHENTICATED" | "UNAUTHENTICATED_TOKEN" => Status::Unauthenticated,
        "OBJECT_NOT_FOUND" => Status::NotFound,
        "OBJECT_ALREADY_EXISTS" => Status::AlreadyExists,
        "FEATURE_NOT_SUPPORTED" => Status::NotImplemented,
        "SYNTAX_ERROR" | "INVALID_PARAMETER_VALUE" => Status::InvalidArguments,
        "INVALID_VALUE_FOR_TYPE" | "NUMERIC_VALUE_OUT_OF_RANGE" => Status::InvalidData,
        "POLICY_VIOLATION" => Status::InvalidData,
        "INTERNAL_ERROR" | "AI_RESPONSE_INVALID" => Status::Internal,
        "AUTHORIZATION_UNAVAILABLE" | "AI_UNAVAILABLE" | "WAREHOUSE_SUSPENDED" => Status::IO,
        "RESOURCE_LIMIT_EXCEEDED" | "SEQUENCE_EXHAUSTED" => Status::Unknown,
        "NO_CURRENT_WAREHOUSE" | "NO_CURRENT_DATABASE" | "NO_CURRENT_SCHEMA" => {
            Status::InvalidState
        }
        "OPERATION_OUTCOME_UNKNOWN" | "CATALOG_VERSION_CHANGED" | "STALE_TABLE_SELECTION" => {
            Status::InvalidState
        }
        _ => match http {
            401 => Status::Unauthenticated,
            403 => Status::Unauthorized,
            404 => Status::NotFound,
            409 => Status::AlreadyExists,
            408 | 504 => Status::Timeout,
            499 => Status::Cancelled,
            400 | 422 => Status::InvalidArguments,
            429 => Status::Unknown,
            500..=599 => Status::Internal,
            _ => Status::Unknown,
        },
    }
}

fn detail(error: &mut Error, key: &str, value: &str) {
    error
        .details
        .get_or_insert_with(Vec::new)
        .push((key.to_owned(), value.as_bytes().to_vec()));
}

/// Convert an Edge SQL API error response to an ADBC error, preserving the
/// server code, SQLSTATE, HTTP status, and query ID. The response body is never
/// copied wholesale when it is not a bounded JSON error object.
pub fn from_http_error(http_status: u16, header_query_id: Option<&str>, body: &[u8]) -> Error {
    let json = serde_json::from_slice::<Value>(body).ok();
    let object = json.as_ref().and_then(Value::as_object);
    let mut code = object
        .and_then(|o| o.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let legacy_error = object
        .and_then(|o| o.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let sqlstate = object
        .and_then(|o| o.get("sqlstate"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut message = object
        .and_then(|o| o.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            object
                .and_then(|o| o.get("error_description"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let query_id = object
        .and_then(|o| o.get("query_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| header_query_id.filter(|s| !s.is_empty()).map(str::to_owned));

    if code.is_none() {
        code = legacy_error.clone();
    }
    let code = code.unwrap_or_else(|| format!("HTTP_{http_status}"));
    if message.is_none() {
        message = legacy_error;
    }
    let message = message.unwrap_or_else(|| {
        let text = String::from_utf8_lossy(body);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            format!("HTTP {http_status}")
        } else {
            // Errors can come from a proxy and be arbitrarily large. Keep the
            // ADBC error bounded and avoid copying HTML or request dumps.
            trimmed.chars().take(1024).collect()
        }
    });

    let mut text = if message == code {
        code.clone()
    } else {
        format!("{code}: {message}")
    };
    if let Some(id) = &query_id {
        text.push_str(&format!(" (query_id={id})"));
    }
    let mut error = Error::with_message_and_status(text, status_for(&code, http_status));
    error.vendor_code = 0;
    set_sqlstate(&mut error, sqlstate.as_deref());
    detail(&mut error, "code", &code);
    detail(&mut error, "http_status", &http_status.to_string());
    if let Some(id) = &query_id {
        detail(&mut error, "query_id", id);
    }
    if let Some(state) = &sqlstate {
        detail(&mut error, "sqlstate", state);
    }
    error
}

pub fn cancelled_error(query_id: Option<&str>) -> Error {
    let mut text = "QUERY_CANCELLED: The statement was cancelled.".to_owned();
    if let Some(id) = query_id {
        text.push_str(&format!(" (query_id={id})"));
    }
    let mut error = Error::with_message_and_status(text, Status::Cancelled);
    set_sqlstate(&mut error, Some("57014"));
    detail(&mut error, "code", "QUERY_CANCELLED");
    detail(&mut error, "sqlstate", "57014");
    if let Some(id) = query_id {
        detail(&mut error, "query_id", id);
    }
    error
}

pub fn query_id_from_error(error: &Error) -> Option<String> {
    error
        .details
        .as_ref()
        .and_then(|details| {
            details
                .iter()
                .find(|(key, _)| key == "query_id")
                .and_then(|(_, value)| String::from_utf8(value.clone()).ok())
        })
        .filter(|id| !id.is_empty())
}

pub fn invalid_argument(message: impl Into<String>) -> Error {
    Error::with_message_and_status(message, Status::InvalidArguments)
}

pub fn invalid_data(message: impl Into<String>) -> Error {
    Error::with_message_and_status(message, Status::InvalidData)
}

pub fn invalid_state(message: impl Into<String>) -> Error {
    Error::with_message_and_status(message, Status::InvalidState)
}

pub fn not_implemented(message: impl Into<String>) -> Error {
    Error::with_message_and_status(message, Status::NotImplemented)
}

pub fn arrow_error(error: Error) -> arrow_schema::ArrowError {
    arrow_schema::ArrowError::ExternalError(Box::new(FetchError(error)))
}

#[derive(Debug)]
struct FetchError(Error);

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.message)
    }
}

impl std::error::Error for FetchError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlstate_text(error: &Error) -> String {
        error
            .sqlstate
            .iter()
            .filter(|c| **c != 0)
            .map(|c| (*c as u8) as char)
            .collect()
    }

    #[test]
    fn preserves_error_fields_and_query_id() {
        let body = br#"{"code":"SYNTAX_ERROR","sqlstate":"42000","message":"bad sql","query_id":"11111111-1111-4111-8111-111111111111"}"#;
        let error = from_http_error(400, None, body);
        assert_eq!(error.status, Status::InvalidArguments);
        assert_eq!(sqlstate_text(&error), "42000");
        assert!(error.message.contains("SYNTAX_ERROR"));
        assert!(
            error
                .message
                .contains("query_id=11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            query_id_from_error(&error).as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn falls_back_to_header_query_id_and_legacy_error() {
        let body = br#"{"code":"INTERNAL_ERROR","sqlstate":"XX000","message":"failed"}"#;
        let error = from_http_error(500, Some("22222222-2222-4222-8222-222222222222"), body);
        assert_eq!(error.status, Status::Internal);
        assert!(
            error
                .message
                .contains("query_id=22222222-2222-4222-8222-222222222222")
        );
        let legacy = from_http_error(401, None, br#"{"error":"invalid_token"}"#);
        assert_eq!(legacy.status, Status::Unauthenticated);
        assert!(legacy.message.contains("invalid_token"));
        assert!(query_id_from_error(&legacy).is_none());
    }

    #[test]
    fn maps_cancel_and_non_json_errors() {
        let cancelled = cancelled_error(Some("33333333-3333-4333-8333-333333333333"));
        assert_eq!(cancelled.status, Status::Cancelled);
        assert_eq!(sqlstate_text(&cancelled), "57014");
        assert!(
            cancelled
                .message
                .contains("query_id=33333333-3333-4333-8333-333333333333")
        );
        let gateway = from_http_error(502, None, b"bad gateway");
        assert_eq!(gateway.status, Status::Internal);
        assert!(gateway.message.contains("HTTP_502"));
        assert!(gateway.message.contains("bad gateway"));
    }
}
