use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::error_body::denial_response;
use serde::Serialize;

use super::error::{HttpDetail, PatchFailure};

// The row patch_model returns; FastAPI's response_model renders it as 200 and the row's JSON.
pub struct UpdatedRow(JsonObject);

impl From<JsonObject> for UpdatedRow {
    fn from(row: JsonObject) -> Self {
        Self(row)
    }
}

impl IntoResponse for UpdatedRow {
    fn into_response(self) -> Response {
        (StatusCode::OK, Json(self.0)).into_response()
    }
}

#[derive(Serialize)]
struct ErrorDetail<'detail> {
    error: &'detail str,
}

#[derive(Serialize)]
struct DetailBody<'detail> {
    detail: ErrorDetail<'detail>,
}

#[derive(Serialize)]
struct MessageBody<'detail> {
    detail: &'detail str,
}

// HTTPException's bare-string or {"error": ...} detail, and openai_exception_handler's body for a ProxyException.
#[must_use]
pub fn failure(failure: PatchFailure) -> Response {
    match failure {
        PatchFailure::Http(exception) => match exception.detail {
            HttpDetail::Message(message) => {
                (exception.status, Json(MessageBody { detail: &message })).into_response()
            }
            HttpDetail::Error(message) => (
                exception.status,
                Json(DetailBody {
                    detail: ErrorDetail { error: &message },
                }),
            )
                .into_response(),
        },
        PatchFailure::Proxy(exception) => denial_response(&exception),
    }
}
