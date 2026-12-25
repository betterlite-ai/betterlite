use std::sync::Arc;

use axum::Json;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_config::loader::ConfigError;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_form::convert::ConvertError;
use betterlite_core::api::request_form::values::FormError;
use betterlite_core::api::request_metadata_safety::error::RequestMetadataSafetyError;
use betterlite_core::skills::operations::HostedSkillOpsError;
use betterlite_core::skills::search::{HostedSkillSearchError, SkillSearchError};
use betterlite_core::skills::store::StoreError;
use betterlite_error::envelope::{DetailBody, ErrorObject, ErrorResponse, WireField};
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_base::request_form::RequestFormError;
use thiserror::Error;

use super::search::SearchDetail;
use crate::app::inference::skill_calls::error::SkillCallError;
use crate::auth::failures::body_too_large_response;
use crate::error_body::unauthenticated;

#[derive(Debug, Error)]
pub enum WriteError {
    #[error("missing skill caller")]
    Unauthenticated,
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("could not read the skill body")]
    Read(#[source] axum::Error),
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error(transparent)]
    Form(#[from] RequestFormError),
    #[error(transparent)]
    Parts(#[from] FormError),
    #[error(transparent)]
    Files(#[from] ConvertError),
    #[error("invalid form field {0}")]
    InvalidForm(String),
    #[error("invalid routing field")]
    Field(#[source] serde_json::Error),
    #[error("{0} must come from the proxy configuration")]
    Credential(&'static str),
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error("could not convert the skill record")]
    Record(#[from] serde_json::Error),
    #[error(transparent)]
    Call(Box<SkillCallError>),
    #[error("skill search failed: {status}")]
    Search {
        status: StatusCode,
        detail: SearchDetail,
    },
    #[error("the skill store could not be initialized")]
    Store(#[from] Arc<StoreError>),
    #[error("could not convert a search result")]
    Projection(#[from] HostedSkillOpsError),
    #[error("could not resolve Anthropic settings")]
    Settings(#[from] Arc<ConfigError>),
    #[error("could not bind the search caller")]
    Caller(#[from] AuthError),
    #[error(transparent)]
    Metadata(#[from] RequestMetadataSafetyError),
    #[error(transparent)]
    Hosted(#[from] HostedSkillSearchError),
}

impl From<SkillCallError> for WriteError {
    fn from(error: SkillCallError) -> Self {
        Self::Call(Box::new(error))
    }
}

impl IntoResponse for WriteError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => unauthenticated(),
            Self::Limit(ApiLimitError::JsonTooLarge { observed, limit }) => {
                body_too_large_response(observed, limit)
            }
            Self::Read(_) | Self::Form(RequestFormError::BodyTooLarge) => {
                StatusCode::PAYLOAD_TOO_LARGE.into_response()
            }
            Self::Body(error) => error.into_response(),
            Self::Call(error) => call_failure(*error),
            Self::Search { status, detail } => {
                (status, Json(DetailBody { detail })).into_response()
            }
            Self::Hosted(HostedSkillSearchError::Search(SkillSearchError::Http {
                status_code,
                detail,
            })) => {
                let status =
                    StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                (status, Json(DetailBody { detail })).into_response()
            }
            Self::Hosted(HostedSkillSearchError::Store(_))
            | Self::Store(_)
            | Self::Settings(_)
            | Self::Caller(_)
            | Self::Projection(_)
            | Self::Logging(_)
            | Self::Record(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            Self::Metadata(_)
            | Self::Form(_)
            | Self::Parts(_)
            | Self::Files(_)
            | Self::InvalidForm(_)
            | Self::Field(_)
            | Self::Credential(_)
            | Self::Limit(_) => bad_request(&self),
        }
    }
}

fn bad_request(error: &WriteError) -> Response {
    if let WriteError::Metadata(invalid) = error {
        let facts = invalid.facts();
        let body = ErrorObject {
            message: invalid.to_string(),
            error_type: WireField::Text(facts.error_type.to_owned()),
            param: facts
                .param
                .map_or(WireField::Null, |name| WireField::Text(name.to_owned())),
            code: WireField::Text(facts.code.to_owned()),
        };
        return (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: body })).into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(DetailBody {
            detail: error.to_string(),
        }),
    )
        .into_response()
}

fn call_failure(error: SkillCallError) -> Response {
    let param = match error.class.metadata().param {
        WireField::Text(text) if text != "None" => WireField::Text(text),
        WireField::Missing(_) | WireField::Text(_) | WireField::Null => WireField::Null,
    };
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorObject {
        message: error.message,
        error_type: WireField::Text(error.error_type),
        param,
        code: WireField::Text(error.status.to_string()),
    };
    let mut response = (status, Json(ErrorResponse { error: body })).into_response();
    for (name, value) in error.headers {
        if let (Ok(key), Ok(text)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            response.headers_mut().insert(key, text);
        }
    }
    response
}
