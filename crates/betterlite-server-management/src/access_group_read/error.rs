use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json as DecisionJson;
use serde::Serialize;
use thiserror::Error;

use crate::management_display_names::DisplayNameError;

use super::protocols::error::AccessGroupStoreError;

#[derive(Debug, Error)]
pub enum AccessGroupReadError {
    #[error("Access group '{access_group_id}' not found")]
    NotFound { access_group_id: String },
    #[error("{}", CommonProxyErrors::NotAllowedAccess.as_str())]
    NotAllowed,
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    DatabaseNotConnected,
    #[error("the stored access group row has no {field} list")]
    InvalidStoredRow { field: &'static str },
    #[error("Unknown team ids: {team_ids}")]
    UnknownTeams { team_ids: String },
    #[error(transparent)]
    Store(#[from] AccessGroupStoreError),
    #[error(transparent)]
    Names(#[from] DisplayNameError),
    #[error(transparent)]
    Cache(#[from] InvalidationError),
    #[error("the access group response was not built")]
    MissingResponse,
}

// LiteLLM_AccessGroupTable stores every list as a required column, so a null one names itself in the error
pub(crate) fn required_list(
    list: Option<&[String]>,
    field: &'static str,
) -> Result<Vec<String>, AccessGroupReadError> {
    list.map(<[String]>::to_vec)
        .ok_or(AccessGroupReadError::InvalidStoredRow { field })
}

#[derive(Serialize)]
#[serde(untagged)]
enum Detail {
    Text(String),
    Object(BTreeMap<String, DecisionJson>),
}

#[derive(Serialize)]
struct DetailBody {
    detail: Detail,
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

// The admin-view and database refusals carry LiteLLM's message in the {"error": ...} detail object
fn error_detail(message: &str) -> Detail {
    Detail::Object(BTreeMap::from([(
        "error".to_owned(),
        DecisionJson::Text(message.to_owned()),
    )]))
}

fn internal_response() -> Response {
    let body = InternalBody {
        error: InternalMessage {
            message: "Internal server error",
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

// An HTTPException answers its detail; any other exception gets the unhandled handler's generic body
impl IntoResponse for AccessGroupReadError {
    fn into_response(self) -> Response {
        match self {
            Self::NotAllowed => (
                StatusCode::FORBIDDEN,
                Json(DetailBody {
                    detail: error_detail(CommonProxyErrors::NotAllowedAccess.as_str()),
                }),
            )
                .into_response(),
            Self::NotFound { access_group_id } => (
                StatusCode::NOT_FOUND,
                Json(DetailBody {
                    detail: Detail::Text(format!("Access group '{access_group_id}' not found")),
                }),
            )
                .into_response(),
            Self::DatabaseNotConnected => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(DetailBody {
                    detail: error_detail(CommonProxyErrors::DbNotConnectedError.as_str()),
                }),
            )
                .into_response(),
            Self::UnknownTeams { team_ids } => (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: Detail::Text(format!("Unknown team ids: {team_ids}")),
                }),
            )
                .into_response(),
            Self::InvalidStoredRow { .. }
            | Self::Store(_)
            | Self::Names(_)
            | Self::Cache(_)
            | Self::MissingResponse => internal_response(),
        }
    }
}
