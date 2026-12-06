use std::fmt::Display;

use axum::http::StatusCode;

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
                error: betterlite_error::proxy_error_types::common::CommonProxyErrors::DbNotConnectedError
                    .as_str()
                    .to_owned(),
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
    pub fn internal(error: &dyn Display) -> Self {
        Self::Internal {
            message: format!("Internal Server Error, {error}"),
            param: "None".to_owned(),
        }
    }

    #[must_use]
    pub fn from_team_callback(error: TeamCallbackError) -> Self {
        match error.failure() {
            Some(failure) => Self::Http(failure),
            None => Self::internal(&error),
        }
    }

    // an access-role lookup failure reaches the catch-all; a denial answers team_access_denied's 403 text
    #[must_use]
    pub fn from_access(
        error: &betterlite_server_base::team_access::error::TeamAccessError,
    ) -> Self {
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
