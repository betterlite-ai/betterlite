use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_db::finops::vantage_settings::VANTAGE_API_KEY;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use super::body::Issue;
use super::body::VantageBodyError;
use super::store::VantageStoreError;

pub(super) const RETRIEVE_FAILED: &str = "Failed to retrieve Vantage settings";
pub(super) const UPDATE_FAILED: &str = "Failed to update Vantage settings";
pub(super) const INITIALIZE_FAILED: &str = "Failed to initialize Vantage settings";
pub(super) const DELETE_FAILED: &str = "Failed to delete Vantage settings";

const NO_FIELDS: &str = "At least one field must be provided for update";
const UPDATE_NOT_FOUND: &str =
    "Vantage settings not found. Please initialize settings first using /vantage/init";
const DELETE_NOT_FOUND: &str = "Vantage settings not found";
const DECRYPT_API_KEY: &str =
    "Failed to decrypt Vantage API key. Check your salt key configuration.";
const DECRYPT_INTEGRATION_TOKEN: &str =
    "Failed to decrypt Vantage integration token. Check your salt key configuration.";

#[derive(Debug, thiserror::Error)]
pub(super) enum VantageRoutesError {
    #[error("the request has no authenticated caller")]
    Unauthenticated,
    #[error("the caller may not access the Vantage settings")]
    Forbidden,
    #[error("At least one field must be provided for update")]
    NoFields,
    #[error("Vantage settings not found. Please initialize settings first using /vantage/init")]
    UpdateNotFound,
    #[error("Vantage settings not found")]
    DeleteNotFound,
    #[error("the database is not connected")]
    DbNotConnected,
    #[error("the stored Vantage credential cannot be decrypted")]
    Decrypt { field: &'static str },
    #[error(transparent)]
    Body(#[from] VantageBodyError),
    #[error("{message}: {source}")]
    Store {
        message: &'static str,
        #[source]
        source: Box<VantageStoreError>,
    },
}

impl VantageRoutesError {
    // A stored credential that will not decrypt is LiteLLM's own 500 detail, not the route's generic failure
    pub(super) fn store(message: &'static str, source: VantageStoreError) -> Self {
        match source {
            VantageStoreError::Settings(SettingsRowError::Decrypt { field }) => {
                Self::Decrypt { field }
            }
            VantageStoreError::Settings(error) => Self::Store {
                message,
                source: Box::new(VantageStoreError::Settings(error)),
            },
            VantageStoreError::Delete(error) => Self::Store {
                message,
                source: Box::new(VantageStoreError::Delete(error)),
            },
        }
    }
}

impl IntoResponse for VantageRoutesError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => unauthenticated(),
            Self::Forbidden => detail_response(
                StatusCode::FORBIDDEN,
                CommonProxyErrors::NotAllowedAccess.as_str().to_owned(),
            ),
            Self::NoFields => detail_response(StatusCode::BAD_REQUEST, NO_FIELDS.to_owned()),
            Self::UpdateNotFound => {
                detail_response(StatusCode::NOT_FOUND, UPDATE_NOT_FOUND.to_owned())
            }
            Self::DeleteNotFound => {
                detail_response(StatusCode::NOT_FOUND, DELETE_NOT_FOUND.to_owned())
            }
            Self::DbNotConnected => detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            ),
            Self::Decrypt { field } => {
                let message = if field == VANTAGE_API_KEY {
                    DECRYPT_API_KEY
                } else {
                    DECRYPT_INTEGRATION_TOKEN
                };
                detail_response(StatusCode::INTERNAL_SERVER_ERROR, message.to_owned())
            }
            Self::Body(error) => issues_response(error.issue()),
            Self::Store { message, source } => detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{message}: {source}"),
            ),
        }
    }
}

fn detail_response(status: StatusCode, detail: String) -> Response {
    let body = DetailBody {
        detail: DetailError { error: detail },
    };
    (status, Json(body)).into_response()
}

fn issues_response(issue: Issue) -> Response {
    let body = IssuesBody {
        detail: vec![issue],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

#[derive(Serialize)]
struct DetailBody {
    detail: DetailError,
}

#[derive(Serialize)]
struct DetailError {
    error: String,
}

#[derive(Serialize)]
struct IssuesBody {
    detail: Vec<Issue>,
}
