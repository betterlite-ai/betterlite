use std::fmt::Display;

use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::team_callback_policy::error::{ErrorDetail, HttpFailure, TeamCallbackError};

// Which route raised the failure, so each one logs the way its Python except block does
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackRoute {
    Add,
    Delete,
}

// The route's own handler failures: an HTTPException, the duplicate ProxyException, or the catch-all 500
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackFailure {
    Http(HttpFailure),
    Proxy { message: String },
    Internal { message: String, param: String },
}

impl CallbackFailure {
    // both routes answer HTTPException(500, detail={"error": CommonProxyErrors.db_not_connected_error.value})
    #[must_use]
    pub fn database_not_connected() -> Self {
        Self::Http(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: ErrorDetail::Error {
                error: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            },
        })
    }

    // the duplicate ProxyException's fixed fields; the message carries the callback, team and event
    #[must_use]
    pub const fn proxy_fields(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Proxy { .. } => Some(("bad_request_error", "callback_name")),
            Self::Http(_) | Self::Internal { .. } => None,
        }
    }

    // every non-HTTP, non-Proxy exception becomes ProxyException(internal_server_error, param=getattr(e, "param", "None"))
    #[must_use]
    pub fn internal(error: &dyn Display) -> Self {
        Self::Internal {
            message: format!("Internal Server Error, {error}"),
            param: "None".to_owned(),
        }
    }

    #[must_use]
    pub fn from_team_callback(error: &TeamCallbackError) -> Self {
        error
            .failure()
            .map_or_else(|| Self::internal(error), Self::Http)
    }

    // an access-role lookup failure reaches the catch-all; a denial answers team_access_denied's 403 text
    #[must_use]
    pub fn from_access(error: &TeamAccessError) -> Self {
        match error.status() {
            Some(403_u16) => Self::Http(HttpFailure {
                status: StatusCode::FORBIDDEN,
                detail: ErrorDetail::Text(error.to_string()),
            }),
            Some(status) => Self::Http(HttpFailure {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                detail: ErrorDetail::Error {
                    error: error.to_string(),
                },
            }),
            None => Self::internal(error),
        }
    }

    // The Python exception this failure stands for, as B865 records it on the failure span
    #[must_use]
    pub fn facts(&self) -> ExceptionFacts {
        let (class_name, message, status) = match self {
            Self::Http(HttpFailure { status, detail }) => {
                ("HTTPException", detail_text(detail), Some(status.as_u16()))
            }
            Self::Proxy { message } => ("ProxyException", message.clone(), Some(400)),
            Self::Internal { message, .. } => ("Exception", message.clone(), None),
        };
        ExceptionFacts {
            class_name: class_name.to_owned(),
            class: None,
            message: Some(message),
            code: None,
            status_code: status,
            response_status_code: status,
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

    // Add logs one exception line for anything else; delete logs ERROR plus a DEBUG traceback
    pub fn log(&self, route: CallbackRoute) {
        let Self::Internal { message, .. } = self else {
            return;
        };
        match route {
            CallbackRoute::Add => tracing::error!(
                "litellm.proxy.proxy_server.add_team_callbacks(): Exception occurred - {message}"
            ),
            CallbackRoute::Delete => {
                tracing::error!(
                    "litellm.proxy.proxy_server.delete_team_callback(): Exception occurred - {message}"
                );
                tracing::debug!("{message}");
            }
        }
    }
}

// the text an HTTPException's detail carries, whichever shape it has
fn detail_text(detail: &ErrorDetail) -> String {
    match detail {
        ErrorDetail::Error { error } => error.clone(),
        ErrorDetail::Text(text) => text.clone(),
    }
}
