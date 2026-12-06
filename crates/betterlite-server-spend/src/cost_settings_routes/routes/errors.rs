use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};

use super::super::decode::DecodeError;
use super::super::validate::ValidationFailure;
use super::ErrorDetail;
use super::ObjectDetail;
use super::TextDetail;
use super::ValidationReply;

pub(super) fn decode_failure(error: DecodeError) -> Response {
    match error {
        DecodeError::Validation(issues) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ValidationReply { detail: &issues }),
        )
            .into_response(),
        DecodeError::Unrepresentable { message } => (
            StatusCode::BAD_REQUEST,
            Json(TextDetail { detail: message }),
        )
            .into_response(),
    }
}

pub(super) fn validation_failure(failure: ValidationFailure) -> Response {
    match failure {
        ValidationFailure::InvalidProviders {
            providers,
            global_allowed,
        } => {
            let allowed = if global_allowed { " or 'global'" } else { "" };
            let detail = format!(
                "Invalid provider(s): {}. Must be valid LiteLLM providers{allowed}. See https://docs.litellm.ai/docs/providers for the full list.",
                providers.join(", ")
            );
            (
                StatusCode::BAD_REQUEST,
                Json(ObjectDetail {
                    detail: ErrorDetail { error: &detail },
                }),
            )
                .into_response()
        }
        ValidationFailure::DiscountRange { provider } => text_failure(format!(
            "Discount for {provider} must be between 0 and 1 (0% to 100%)"
        )),
        ValidationFailure::MarginPercentageRange { provider } => text_failure(format!(
            "Margin percentage for {provider} must be between 0 and 10 (0% to 1000%)"
        )),
        ValidationFailure::FixedAmountNegative { provider } => text_failure(format!(
            "Fixed margin amount for {provider} must be non-negative"
        )),
        ValidationFailure::EmptyMargin { provider } => text_failure(format!(
            "Margin config for {provider} cannot be empty. Must include 'percentage' and/or 'fixed_amount'"
        )),
    }
}

fn text_failure(detail: String) -> Response {
    let body = TextDetail { detail };
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

pub(super) fn save_failure(prefix: &str, reason: &str) -> Response {
    let detail = format!("{prefix}{reason}");
    tracing::error!("{detail}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ObjectDetail {
            detail: ErrorDetail { error: &detail },
        }),
    )
        .into_response()
}

pub(super) fn configuration_failure(message: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ObjectDetail {
            detail: ErrorDetail { error: message },
        }),
    )
        .into_response()
}
