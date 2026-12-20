use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use serde::Serialize;

use super::query::{CaptureQueryError, ValidationIssue};

pub const MAX_RANGE_DAYS: i64 = 180;

#[derive(Debug)]
pub(super) enum CaptureRouteError {
    Validation(CaptureQueryError),
    Forbidden,
    NoDatabase,
    ReversedRange,
    RangeTooLarge,
    CredentialMissing {
        provider: SpendCaptureProvider,
        env_var: String,
    },
    RequestFailed {
        provider: SpendCaptureProvider,
        detail: String,
    },
    InternalFailure,
}

// SpendCaptureProvider is a str enum; its wire value is what the detail text names.
pub(super) const fn provider_text(provider: SpendCaptureProvider) -> &'static str {
    match provider {
        SpendCaptureProvider::Openai => "openai",
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

enum Detail {
    Validation(Vec<ValidationIssue>),
    Message(StatusCode, String),
}

impl IntoResponse for CaptureRouteError {
    fn into_response(self) -> Response {
        match self.detail() {
            Detail::Validation(issues) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ValidationBody { detail: issues }),
            )
                .into_response(),
            Detail::Message(status, message) => {
                (status, Json(DetailBody { detail: message })).into_response()
            }
        }
    }
}

impl CaptureRouteError {
    fn detail(self) -> Detail {
        match self {
            Self::Validation(error) => Detail::Validation(error.issues),
            Self::Forbidden => Detail::Message(
                StatusCode::FORBIDDEN,
                "Only proxy admins can read the capture rate".to_owned(),
            ),
            Self::NoDatabase => Detail::Message(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            ),
            Self::ReversedRange => Detail::Message(
                StatusCode::BAD_REQUEST,
                "end_date must not be before start_date".to_owned(),
            ),
            Self::RangeTooLarge => Detail::Message(
                StatusCode::BAD_REQUEST,
                format!("Date range too large; maximum is {MAX_RANGE_DAYS} days"),
            ),
            Self::CredentialMissing { provider, env_var } => Detail::Message(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "{env_var} is not set on the proxy, so the {} bill cannot be read",
                    provider_text(provider)
                ),
            ),
            Self::RequestFailed { provider, detail } => Detail::Message(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Could not read the {} bill: {detail}",
                    provider_text(provider)
                ),
            ),
            // an unexpected failure answers like the framework's own 500 and keeps the error text in the log
            Self::InternalFailure => Detail::Message(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error".to_owned(),
            ),
        }
    }
}
