use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::DetailBody;

use super::super::decode::DecodeError;
use super::super::decode::ValidationIssue;
use super::super::validate::ValidationFailure;
use super::ErrorDetail;

enum Failure {
    Validation(Vec<ValidationIssue>),
    Text(String),
    Object { status: StatusCode, message: String },
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Self::Validation(issues) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody {
                    detail: issues.as_slice(),
                }),
            )
                .into_response(),
            Self::Text(detail) => {
                (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response()
            }
            Self::Object { status, message } => (
                status,
                Json(DetailBody {
                    detail: ErrorDetail { error: &message },
                }),
            )
                .into_response(),
        }
    }
}

impl From<DecodeError> for Failure {
    fn from(error: DecodeError) -> Self {
        match error {
            DecodeError::Validation(issues) => Self::Validation(issues),
            DecodeError::Unrepresentable { message } => Self::Text(message),
        }
    }
}

impl From<ValidationFailure> for Failure {
    fn from(failure: ValidationFailure) -> Self {
        match failure {
            ValidationFailure::InvalidProviders {
                providers,
                global_allowed,
            } => Self::Object {
                status: StatusCode::BAD_REQUEST,
                message: invalid_providers_detail(&providers, global_allowed),
            },
            ValidationFailure::DiscountRange { provider } => Self::Text(format!(
                "Discount for {provider} must be between 0 and 1 (0% to 100%)"
            )),
            ValidationFailure::MarginPercentageRange { provider } => Self::Text(format!(
                "Margin percentage for {provider} must be between 0 and 10 (0% to 1000%)"
            )),
            ValidationFailure::FixedAmountNegative { provider } => Self::Text(format!(
                "Fixed margin amount for {provider} must be non-negative"
            )),
            ValidationFailure::EmptyMargin { provider } => Self::Text(format!(
                "Margin config for {provider} cannot be empty. Must include 'percentage' and/or 'fixed_amount'"
            )),
        }
    }
}

impl IntoResponse for DecodeError {
    fn into_response(self) -> Response {
        Failure::from(self).into_response()
    }
}

impl IntoResponse for ValidationFailure {
    fn into_response(self) -> Response {
        Failure::from(self).into_response()
    }
}

fn invalid_providers_detail(providers: &[String], global_allowed: bool) -> String {
    let allowed = if global_allowed { " or 'global'" } else { "" };
    format!(
        "Invalid provider(s): {}. Must be valid LiteLLM providers{allowed}. See https://docs.litellm.ai/docs/providers for the full list.",
        providers.join(", ")
    )
}

pub(super) fn save_failure(prefix: &str, reason: &str) -> Response {
    let message = format!("{prefix}{reason}");
    tracing::error!("{message}");
    Failure::Object {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message,
    }
    .into_response()
}

pub(super) fn configuration_failure(message: &str) -> Response {
    Failure::Object {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: message.to_owned(),
    }
    .into_response()
}
