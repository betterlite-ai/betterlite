use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json as DecisionJson;
use serde::Serialize;
use thiserror::Error;

use crate::access_group_read::error::AccessGroupReadError;
use crate::access_group_read::protocols::error::AccessGroupStoreError;

const MAX_CHAIN_LINKS: usize = 32;

#[derive(Debug, Error)]
pub enum AccessGroupWriteError {
    #[error("Access group '{access_group_name}' already exists")]
    DuplicateName { access_group_name: String },
    #[error("Access group '{access_group_id}' not found")]
    NotFound { access_group_id: String },
    #[error("Unknown team ids: {team_ids}")]
    UnknownTeams { team_ids: String },
    #[error(transparent)]
    Store(#[from] AccessGroupStoreError),
    #[error(transparent)]
    Cache(#[from] InvalidationError),
    #[error("{message}")]
    Internal { message: String },
}

impl AccessGroupWriteError {
    #[must_use]
    pub fn internal<Message>(message: Message) -> Self
    where
        Message: Display,
    {
        Self::Internal {
            message: message.to_string(),
        }
    }
}

// The read layer's failures a write transaction can meet; only the two the write path names keep their shape
pub(super) fn from_read_error(error: AccessGroupReadError) -> AccessGroupWriteError {
    match error {
        AccessGroupReadError::UnknownTeams { team_ids } => {
            AccessGroupWriteError::UnknownTeams { team_ids }
        }
        AccessGroupReadError::Store(error) => AccessGroupWriteError::Store(error),
        error @ (AccessGroupReadError::NotFound { .. }
        | AccessGroupReadError::NotAllowed
        | AccessGroupReadError::DatabaseNotConnected
        | AccessGroupReadError::InvalidStoredRow { .. }
        | AccessGroupReadError::Names(_)
        | AccessGroupReadError::Cache(_)
        | AccessGroupReadError::MissingResponse) => {
            AccessGroupWriteError::internal(error.to_string())
        }
    }
}

// LiteLLM's catch accepts any exception whose text names a unique constraint, whichever layer raised it
#[must_use]
pub fn is_unique_conflict(error: &AccessGroupWriteError) -> bool {
    walk_chain(error, |text| {
        text.to_lowercase().contains("unique constraint") || text.contains("P2002")
    })
}

// Prisma's P2025 text and the record-not-found shape both mean the row vanished before the delete wrote
fn is_record_not_found(error: &AccessGroupWriteError) -> bool {
    if matches!(error, AccessGroupWriteError::NotFound { .. }) {
        return true;
    }
    walk_chain(error, |text| {
        text.contains("P2025")
            || (text.to_lowercase().contains("record") && text.to_lowercase().contains("not found"))
    })
}

// B872's infrastructure predicate finds the transport fault through thiserror's transparent variants
fn is_infrastructure(error: &AccessGroupWriteError) -> bool {
    let AccessGroupWriteError::Store(AccessGroupStoreError::Database(db)) = error else {
        return false;
    };
    is_native_transport_error(db)
}

fn walk_chain<Matches>(error: &AccessGroupWriteError, matches: Matches) -> bool
where
    Matches: Fn(&str) -> bool,
{
    let mut source: Option<&(dyn Error + 'static)> = Some(error);
    let mut links = 0_usize;
    while let Some(current) = source {
        if links >= MAX_CHAIN_LINKS {
            break;
        }
        if matches(&current.to_string()) {
            return true;
        }
        source = current.source();
        links = links.saturating_add(1);
    }
    false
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

fn text_body(status: StatusCode, detail: String) -> Response {
    (
        status,
        Json(DetailBody {
            detail: Detail::Text(detail),
        }),
    )
        .into_response()
}

fn object_body(status: StatusCode, message: &str) -> Response {
    let detail = Detail::Object(BTreeMap::from([(
        "error".to_owned(),
        DecisionJson::Text(message.to_owned()),
    )]));
    (status, Json(DetailBody { detail })).into_response()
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

// Create and PUT rethrow an HTTPException-shaped failure and answer every other exception with the unhandled body
#[must_use]
pub fn create_response(error: AccessGroupWriteError) -> Response {
    match error {
        AccessGroupWriteError::DuplicateName { access_group_name } => text_body(
            StatusCode::CONFLICT,
            format!("Access group '{access_group_name}' already exists"),
        ),
        AccessGroupWriteError::NotFound { access_group_id } => text_body(
            StatusCode::NOT_FOUND,
            format!("Access group '{access_group_id}' not found"),
        ),
        AccessGroupWriteError::UnknownTeams { team_ids } => text_body(
            StatusCode::BAD_REQUEST,
            format!("Unknown team ids: {team_ids}"),
        ),
        AccessGroupWriteError::Store(_)
        | AccessGroupWriteError::Cache(_)
        | AccessGroupWriteError::Internal { .. } => internal_response(),
    }
}

// DELETE's catch maps both transaction and post-commit failures; infrastructure classification wins first
#[must_use]
pub fn delete_response(error: AccessGroupWriteError, access_group_id: &str) -> Response {
    if is_infrastructure(&error) {
        return text_body(
            StatusCode::SERVICE_UNAVAILABLE,
            CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        );
    }
    if is_record_not_found(&error) {
        return text_body(
            StatusCode::NOT_FOUND,
            format!("Access group '{access_group_id}' not found"),
        );
    }
    text_body(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to delete access group. Please try again.".to_owned(),
    )
}

pub(super) fn map_unique_conflict(
    error: AccessGroupWriteError,
    access_group_name: &str,
) -> AccessGroupWriteError {
    if is_unique_conflict(&error) {
        return AccessGroupWriteError::DuplicateName {
            access_group_name: access_group_name.to_owned(),
        };
    }
    error
}
