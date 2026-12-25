use super::decode::SearchKind;
use crate::{
    config_overlay_port::ConfigOverlayPortError,
    settings_services::error::{SettingsSchemaError, SettingsUpdateError},
};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_error::envelope::DetailBody;
use betterlite_server_management::ui_settings_routes::decode::{PatchBodyError, ValidationIssue};
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SearchError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Schema(#[from] SettingsSchemaError),
    #[error(transparent)]
    Shared(#[from] SettingsUpdateError),
    #[error(transparent)]
    Body(PatchBodyError),
    #[error("invalid search settings")]
    Validation(Vec<ValidationIssue>),
    #[error("search settings exceed the body limit")]
    TooLarge,
    #[error("only proxy administrators can update settings")]
    Forbidden(SearchKind),
    #[error("database not connected")]
    MissingDatabase(SearchKind),
    #[error("invalid stored search settings: {0}")]
    Stored(#[source] Box<Self>),
}

#[derive(Serialize)]
struct ErrorDetail {
    error: &'static str,
}
impl IntoResponse for SearchError {
    fn into_response(self) -> Response {
        match self {
            Self::Shared(error) => error.into_response(),
            Self::Forbidden(kind) => (
                StatusCode::FORBIDDEN,
                Json(DetailBody {
                    detail: kind.forbidden(),
                }),
            )
                .into_response(),
            Self::MissingDatabase(kind) => missing_database(kind),
            Self::Validation(detail) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody { detail }),
            )
                .into_response(),
            Self::Body(error) => invalid_body(&error),
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            Self::Json(_) | Self::Schema(_) | Self::Stored(_) => {
                tracing::error!(error = %self, "search settings failed");
                SettingsUpdateError::Overlay(ConfigOverlayPortError::Reload).into_response()
            }
        }
    }
}

fn missing_database(kind: SearchKind) -> Response {
    let message = "Database not connected. Please connect a database.";
    match kind {
        SearchKind::ToolSearch => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody { detail: message }),
        )
            .into_response(),
        SearchKind::Semantic | SearchKind::WebSearch => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody {
                detail: ErrorDetail { error: message },
            }),
        )
            .into_response(),
    }
}

fn invalid_body(error: &PatchBodyError) -> Response {
    let mut issue = error.issue();
    if matches!(error, PatchBodyError::NotAnObject) {
        issue.kind = "model_attributes_type";
        issue.msg = "Input should be a valid dictionary or object to extract fields from";
    }
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(DetailBody {
            detail: vec![issue],
        }),
    )
        .into_response()
}
