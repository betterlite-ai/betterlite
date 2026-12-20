use std::collections::BTreeMap;
use std::fmt::Display;

use axum::http::StatusCode;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::model_effective_fields::error::{ModelFieldError, Refusal};
use crate::model_ptu_pricing::error::PtuPricingError;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_write_fields::error::{Detail, ModelWriteError};

// CommonProxyErrors.db_not_connected_error.value, the detail of the HTTPException patch_model raises first
pub const DB_NOT_CONNECTED: &str = CommonProxyErrors::DbNotConnectedError.as_str();
pub const STORAGE_DISABLED: &str = "Model updates only supported for DB-stored models";
pub const CONFIG_MODEL: &str =
    "Cannot edit config-based model. Store model in DB via /model/new first.";
pub const BLOCKED_ADMIN_ONLY: &str = "Only proxy admins can change a model's blocked flag.";

// The store answers this message when its stamped update matched no row; the route turns it into the 404.
pub const MISSING_ROW: &str = "the model row was not updated";

// Starlette's HTTPException detail: a bare string, or the {"error": ...} dict LiteLLM's checks raise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpDetail {
    Message(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpFailure {
    pub status: StatusCode,
    pub detail: HttpDetail,
}

// The two exceptions patch_model lets out unchanged: the HTTPException its outer handler renders, and a ProxyException.
#[derive(Debug)]
pub enum PatchFailure {
    Http(HttpFailure),
    Proxy(Box<ProxyException>),
}

#[must_use]
pub fn db_not_connected() -> PatchFailure {
    PatchFailure::Http(HttpFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: HttpDetail::Error(DB_NOT_CONNECTED.to_owned()),
    })
}

#[must_use]
pub fn storage_disabled() -> PatchFailure {
    proxy_failure(
        STORAGE_DISABLED.to_owned(),
        ProxyErrorTypes::ValidationError,
        400,
        None,
    )
}

#[must_use]
pub fn config_model() -> PatchFailure {
    proxy_failure(
        CONFIG_MODEL.to_owned(),
        ProxyErrorTypes::ValidationError,
        400,
        None,
    )
}

#[must_use]
pub fn unknown_model(model_id: &str) -> PatchFailure {
    proxy_failure(
        format!("Model {model_id} not found on proxy."),
        ProxyErrorTypes::NotFoundError,
        404,
        None,
    )
}

#[must_use]
pub fn blocked_admin_only() -> PatchFailure {
    proxy_failure(
        BLOCKED_ADMIN_ONLY.to_owned(),
        ProxyErrorTypes::AuthError,
        403,
        Some("blocked".to_owned()),
    )
}

#[must_use]
pub fn proxy_failure(
    message: String,
    error_type: ProxyErrorTypes,
    status: u16,
    param: Option<String>,
) -> PatchFailure {
    PatchFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.to_string(),
        param,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

// The catch-all at the end of patch_model, reached by anything that is not already one of the two exceptions.
#[must_use]
pub fn unexpected(error: &dyn Display) -> PatchFailure {
    proxy_failure(
        format!("Error updating model: {error}"),
        ProxyErrorTypes::InternalServerError,
        500,
        None,
    )
}

// A member router policy refusal is an HTTPException in LiteLLM; the hook carries no status, so it answers 400 as add_new_model's does until B378 registers one.
#[must_use]
pub fn member_refused(refusal: &dyn Display) -> PatchFailure {
    PatchFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: HttpDetail::Message(format!("Authentication Error, {refusal}")),
    })
}

// LiteLLM's checks raise HTTPException for a message/dict detail and ProxyException when they build one.
#[must_use]
pub fn from_write(error: &ModelWriteError) -> PatchFailure {
    let Some(rejection) = error.rejection() else {
        return unexpected(error);
    };
    match rejection.detail {
        Detail::Message(message) => PatchFailure::Http(HttpFailure {
            status: rejection.status,
            detail: HttpDetail::Message(message),
        }),
        Detail::Error(message) => PatchFailure::Http(HttpFailure {
            status: rejection.status,
            detail: HttpDetail::Error(message),
        }),
        Detail::Proxy(exception) => PatchFailure::Proxy(exception),
    }
}

#[must_use]
pub fn from_field(error: &ModelFieldError) -> PatchFailure {
    let refusal = error.refusal();
    let status = refusal.status;
    refusal_failure(error.to_string(), refusal, status)
}

#[must_use]
pub fn from_ptu(error: &PtuPricingError) -> PatchFailure {
    let refusal = Refusal::from(error);
    let status = refusal.status;
    refusal_failure(error.to_string(), refusal, status)
}

fn refusal_failure(message: String, refusal: Refusal, status: u16) -> PatchFailure {
    match refusal.error_type {
        Some(error_type) => proxy_failure(message, error_type, status, refusal.param),
        None => PatchFailure::Http(HttpFailure {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail: HttpDetail::Message(message),
        }),
    }
}

// A refused B836 write keeps its own exception; any other storage failure is the outer 500, except a missing row, which answers 404.
#[must_use]
pub fn from_team_assignment(failure: ModelTeamAssignmentError, model_id: &str) -> PatchFailure {
    match failure {
        ModelTeamAssignmentError::Write(error) => from_write(&error),
        ModelTeamAssignmentError::Fields(error) => from_field(&error),
        ModelTeamAssignmentError::Ptu(error) => from_ptu(&error),
        ModelTeamAssignmentError::Failure { message } if message == MISSING_ROW => {
            unknown_model(model_id)
        }
        ModelTeamAssignmentError::Database(error) => unexpected(&error),
        ModelTeamAssignmentError::Table(error) => unexpected(&error),
        ModelTeamAssignmentError::Rows(error) => unexpected(&error),
        ModelTeamAssignmentError::Secrets(error) => unexpected(&error),
        ModelTeamAssignmentError::TeamModels(error) => error.detail().map_or_else(
            || unexpected(&error),
            |detail| {
                PatchFailure::Http(HttpFailure {
                    status: error.status_code(),
                    detail: HttpDetail::Error(detail),
                })
            },
        ),
        ModelTeamAssignmentError::Cleanup(error) => unexpected(&error),
        ModelTeamAssignmentError::Row { source } => unexpected(&source),
        ModelTeamAssignmentError::NoDatabase => unexpected(&"No db connected"),
        ModelTeamAssignmentError::Failure { message } => unexpected(&message),
    }
}
