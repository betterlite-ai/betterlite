use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

// The failures GET /v2/model/info answers: an HTTPException's status and detail, B1217's 503, or an unhandled exception's 500.
#[derive(Debug, thiserror::Error)]
pub enum ModelInfoV2Error {
    #[error("the model info request failed with status {}", status.as_u16())]
    Detail { status: StatusCode, detail: Json },
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the model info request failed: {0}")]
    Internal(String),
}

impl ModelInfoV2Error {
    #[must_use]
    pub fn error(status: StatusCode, message: &str) -> Self {
        let mut detail = JsonObject::new();
        detail.insert("error".to_owned(), Json::Text(message.to_owned()));
        Self::Detail {
            status,
            detail: Json::Object(detail),
        }
    }

    #[must_use]
    pub const fn message(status: StatusCode, message: String) -> Self {
        Self::Detail {
            status,
            detail: Json::Text(message),
        }
    }

    #[must_use]
    pub fn database_not_connected() -> Self {
        Self::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str(),
        )
    }

    #[must_use]
    pub fn sort_order_invalid(sort_order: &str) -> Self {
        Self::message(
            StatusCode::BAD_REQUEST,
            format!("Invalid sortOrder: {sort_order}. Must be 'asc' or 'desc'"),
        )
    }
}

impl IntoResponse for ModelInfoV2Error {
    fn into_response(self) -> Response {
        match &self {
            Self::Detail { status, detail } => {
                let body = DetailBody {
                    detail: detail.clone(),
                };
                (*status, AxumJson(body)).into_response()
            }
            Self::DatabaseUnavailable => database_unavailable(),
            Self::Internal(_) => unhandled(&self),
        }
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: Json,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

fn unhandled(error: &ModelInfoV2Error) -> Response {
    tracing::error!(error = %error, "the model info v2 request failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, AxumJson(body)).into_response()
}

// B1217's projection, whose status is the 503 constant.
fn database_unavailable() -> Response {
    let unavailable = service_unavailable_error(&Chain::default());
    let body = ErrorResponse {
        error: ErrorObject {
            message: unavailable.message,
            error_type: WireField::Text(unavailable.error_type.to_owned()),
            param: WireField::Text(unavailable.param.to_owned()),
            code: WireField::Text(unavailable.code.to_owned()),
        },
    };
    (StatusCode::SERVICE_UNAVAILABLE, AxumJson(body)).into_response()
}
