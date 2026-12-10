use super::decode::DecodeError;
use crate::config_overlay_port::ConfigOverlayPortError;
use crate::settings_services::error::{SettingsSchemaError, SettingsUpdateError};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::user_repository::RowDecodeError;
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SignupError {
    #[error("{0}")]
    Reference(String),
    #[error("Database not connected. Please connect a database.")]
    NoDatabase,
    #[error(transparent)]
    Decode(#[from] DecodeError),
    // LiteLLM builds the model from the stored block, so a bad one raises and its handler answers 500
    #[error(transparent)]
    Stored(DecodeError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Schema(#[from] SettingsSchemaError),
    #[error(transparent)]
    Shared(#[from] SettingsUpdateError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Organization(#[from] DbError<RowDecodeError>),
    #[error(transparent)]
    Team(#[from] TeamRecordError),
}
#[derive(Serialize)]
struct Detail<T> {
    detail: T,
}
#[derive(Serialize)]
struct ReferenceError {
    error: String,
}
#[derive(Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<String>,
    msg: String,
}

impl IntoResponse for SignupError {
    fn into_response(self) -> Response {
        match self {
            Self::Reference(message) => (
                StatusCode::BAD_REQUEST,
                Json(Detail {
                    detail: ReferenceError { error: message },
                }),
            )
                .into_response(),
            Self::NoDatabase => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(Detail {
                    detail: ReferenceError {
                        error: Self::NoDatabase.to_string(),
                    },
                }),
            )
                .into_response(),
            Self::Decode(error) => validation_response(&error),
            Self::Shared(error) => error.into_response(),
            Self::Database(source) if is_native_transport_error(&source) => {
                SettingsUpdateError::Overlay(ConfigOverlayPortError::DatabaseUnavailable)
                    .into_response()
            }
            Self::Organization(source) if is_native_transport_error(&source) => {
                SettingsUpdateError::Overlay(ConfigOverlayPortError::DatabaseUnavailable)
                    .into_response()
            }
            Self::Json(_)
            | Self::Schema(_)
            | Self::Stored(_)
            | Self::Database(_)
            | Self::Organization(_)
            | Self::Team(_) => {
                tracing::error!(error = %self, "signup defaults failed");
                SettingsUpdateError::Overlay(ConfigOverlayPortError::Reload).into_response()
            }
        }
    }
}

fn validation_response(error: &DecodeError) -> Response {
    let field = match error {
        DecodeError::Json { field, .. } => field.clone(),
        DecodeError::TooLarge => "body".to_owned(),
        DecodeError::Permission(_) => "team_member_permissions".to_owned(),
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(Detail {
            detail: vec![Issue {
                kind: "value_error",
                loc: vec!["body".to_owned(), field],
                msg: error.to_string(),
            }],
        }),
    )
        .into_response()
}
