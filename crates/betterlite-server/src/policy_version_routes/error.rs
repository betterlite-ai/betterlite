use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::policy_versions::VersionError;
use betterlite_db::policy_versions::error::PolicyVersionError;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};
use serde::Serialize;

use super::request::{Issue, PolicyVersionRequestError};
use crate::auth::auth_identity::AuthContext;
use crate::caller_identity::caller_identity;

pub(super) const DATABASE_NOT_CONNECTED: &str = "Database not connected";

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [Issue; 1],
}

pub(super) fn validation_response(error: PolicyVersionRequestError) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: [error.issue],
        }),
    )
        .into_response()
}

pub(super) fn database_missing() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(DetailBody {
            detail: String::from(DATABASE_NOT_CONNECTED),
        }),
    )
        .into_response()
}

pub(super) fn service_response<Client, Value>(
    result: Result<Value, VersionError<Client>>,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource,
    Value: Serialize,
{
    match result {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(error) => (
            failure_status(&error),
            Json(DetailBody {
                detail: error.to_string(),
            }),
        )
            .into_response(),
    }
}

pub(super) fn caller_user(caller: &AuthContext) -> Option<String> {
    match caller_identity(&caller.principal) {
        Ok(identity) => identity.user_id,
        // a key always serializes, so no caller reaches this arm
        Err(_source) => None,
    }
}

// Each operation only builds its own variants, so one table matches every route's status mapping
pub(super) const fn failure_status<Failure>(error: &PolicyVersionError<Failure>) -> StatusCode
where
    Failure: Error + Send + Sync + 'static,
{
    match error {
        PolicyVersionError::PolicyNotFound(..)
        | PolicyVersionError::SourceNotFound(..)
        | PolicyVersionError::NoProduction(..) => StatusCode::NOT_FOUND,
        PolicyVersionError::InvalidStatus(..)
        | PolicyVersionError::OnlyDraftCanBePublished(..)
        | PolicyVersionError::OnlyDraftOrPublished(..)
        | PolicyVersionError::DraftCannotBePromoted(..) => StatusCode::BAD_REQUEST,
        PolicyVersionError::SourceNameMismatch(..)
        | PolicyVersionError::RegistryParse(..)
        | PolicyVersionError::Json(..)
        | PolicyVersionError::Database(..) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
