use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    response::{IntoResponse as _, Response},
    routing::post,
};
use http::StatusCode;
use serde::Serialize;

use super::{estimate::AttachmentImpact, request::decode_impact_request};

pub fn routes(service: Option<AttachmentImpact>) -> Router {
    Router::new()
        .route("/policies/attachments/estimate-impact", post(estimate))
        .with_state(service)
}

#[derive(Serialize)]
struct Failure {
    detail: String,
}

async fn estimate(State(service): State<Option<AttachmentImpact>>, body: Bytes) -> Response {
    let request = match decode_impact_request(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let detail = if let Some(impact) = service {
        match impact.estimate(&request).await {
            Ok(result) => return Json(result).into_response(),
            Err(error) => {
                tracing::error!("Error estimating attachment impact: {error}");
                error.to_string()
            }
        }
    } else {
        "Database not connected".to_owned()
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(Failure { detail })).into_response()
}
