use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::policy_versions::error::PolicyVersionError;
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

pub(super) fn detail(status: StatusCode, text: String) -> Response {
    (status, Json(DetailBody { detail: text })).into_response()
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

pub(super) fn caller_user(caller: &AuthContext) -> Option<String> {
    match caller_identity(&caller.principal) {
        Ok(identity) => identity.user_id,
        // a key always serializes, so no caller reaches this arm
        Err(_source) => None,
    }
}

pub(super) fn create_failure_status<Failure>(error: &PolicyVersionError<Failure>) -> StatusCode
where
    Failure: Error + Send + Sync + 'static,
{
    if matches!(
        error,
        PolicyVersionError::SourceNotFound(..) | PolicyVersionError::NoProduction(..)
    ) {
        return StatusCode::NOT_FOUND;
    }
    StatusCode::INTERNAL_SERVER_ERROR
}

pub(super) fn update_failure_status<Failure>(error: &PolicyVersionError<Failure>) -> StatusCode
where
    Failure: Error + Send + Sync + 'static,
{
    if matches!(
        error,
        PolicyVersionError::InvalidStatus(..)
            | PolicyVersionError::OnlyDraftCanBePublished(..)
            | PolicyVersionError::OnlyDraftOrPublished(..)
            | PolicyVersionError::DraftCannotBePromoted(..)
    ) {
        return StatusCode::BAD_REQUEST;
    }
    if matches!(error, PolicyVersionError::PolicyNotFound(..)) {
        return StatusCode::NOT_FOUND;
    }
    StatusCode::INTERNAL_SERVER_ERROR
}

pub(super) fn compare_failure_status<Failure>(error: &PolicyVersionError<Failure>) -> StatusCode
where
    Failure: Error + Send + Sync + 'static,
{
    if matches!(error, PolicyVersionError::PolicyNotFound(..)) {
        return StatusCode::NOT_FOUND;
    }
    StatusCode::INTERNAL_SERVER_ERROR
}
