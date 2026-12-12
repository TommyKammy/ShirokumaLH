//! Internal bulk delivery from the native edge. Never echo event payloads on error.
use super::*;
use axum::extract::rejection::JsonRejection;
use shirokuma_engine::audit::AuditBatch;

pub(super) async fn append(
    State(engine): State<Arc<Engine>>,
    request: Result<Json<AuditBatch>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(batch) = request.map_err(|_| {
        EngineError::new(ErrorCode::InvalidParameterValue, "Invalid audit payload.")
    })?;
    let accepted = engine
        .append_audit(batch)
        .await
        .map_err(|e| EngineError::new(e.code, "Audit batch was not acknowledged."))?;
    Ok(Json(json!({"accepted": accepted})).into_response())
}
