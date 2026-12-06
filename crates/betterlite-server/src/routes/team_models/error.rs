use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_models::error::TeamModelsError;
use serde::Serialize;

use super::LocSegment;

// FastAPI's request validation issue: type, loc and msg, with the input field left out
#[derive(Serialize)]
pub(super) struct Issue {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) loc: Vec<LocSegment>,
    pub(super) msg: &'static str,
}

#[derive(Serialize)]
pub(super) struct IssuesBody {
    pub(super) detail: Vec<Issue>,
}

#[derive(Serialize)]
struct DetailBody {
    detail: DetailError,
}

#[derive(Serialize)]
struct DetailError {
    error: String,
}

// Every failure these routes answer with; the three declared ones keep LiteLLM's status and detail
#[derive(Debug, thiserror::Error)]
pub(crate) enum RouteError {
    #[error(transparent)]
    Models(#[from] TeamModelsError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
}

impl RouteError {
    pub(super) fn facts(&self) -> ExceptionFacts {
        let (class_name, status) = match self {
            Self::Models(TeamModelsError::NoDatabase) => {
                ("HTTPException", Some(StatusCode::INTERNAL_SERVER_ERROR))
            }
            Self::Models(TeamModelsError::TeamNotFound { .. }) => {
                ("HTTPException", Some(StatusCode::NOT_FOUND))
            }
            Self::Models(TeamModelsError::Forbidden) => {
                ("HTTPException", Some(StatusCode::FORBIDDEN))
            }
            Self::Models(
                TeamModelsError::AccessLookup
                | TeamModelsError::Store(_)
                | TeamModelsError::Record(_)
                | TeamModelsError::Access(_)
                | TeamModelsError::Refresh(_),
            )
            | Self::Access(_)
            | Self::DefaultAuth(_) => ("Exception", None),
        };
        ExceptionFacts {
            class_name: class_name.to_owned(),
            class: None,
            message: Some(self.to_string()),
            code: None,
            status_code: status.map(|found| found.as_u16()),
            response_status_code: status.map(|found| found.as_u16()),
            llm_provider: None,
            category: None,
            rate_limit_type: None,
            budget_entity_type: None,
            budget_entity_id: None,
            budget_limit: None,
            budget_spend: None,
            proxy_type: None,
            headers: None,
            response_headers: None,
            litellm_response_headers: None,
            traceback_lines: Vec::new(),
        }
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        match &self {
            Self::Models(error) => match error.detail() {
                Some(message) => {
                    let detail = DetailBody {
                        detail: DetailError { error: message },
                    };
                    (error.status_code(), Json(detail)).into_response()
                }
                None => internal(&self),
            },
            Self::Access(_) | Self::DefaultAuth(_) => internal(&self),
        }
    }
}

// LiteLLM's otel_unhandled_exception_handler answers an unexpected failure with message and type only
fn internal(error: &RouteError) -> Response {
    tracing::error!(error = %error, "the team model write failed");
    let body = InternalBody {
        error: InternalMessage {
            message: "Internal server error",
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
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
