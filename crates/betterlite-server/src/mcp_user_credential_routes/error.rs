use std::collections::BTreeMap;
use std::error::Error as StdError;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_mcp::byok_token_exchange::ports::SinkError;
use betterlite_mcp::registry::resolution::{ResolveError, ServerAccessCheck};
use serde::Serialize;
use thiserror::Error;

use crate::error_handlers::request::failure_facts;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::management_visibility::{ADMIN_REQUIRED, CredentialTargetError, MISSING_USER_ID};
use crate::proxy_helpers::checks::ProxyCheckError;

use super::body::InputRefusal;

pub(crate) const DATABASE_NOT_CONNECTED: &str =
    "Database not connected. Connect a database to your proxy";
pub(crate) const BYOK_NOT_SUPPORTED: &str = "This MCP server does not support BYOK credentials";
pub(crate) const ADMIN_LIST_REQUIRED: &str =
    "Admin access required to view MCP server user credentials.";
pub(crate) const BINDING_REFUSED: &str = "oauth_identity_binding_enforced";
pub(crate) const BINDING_DESCRIPTION: &str = "Direct credential storage is disabled for this server: its OAuth identity binding is enforced and this endpoint cannot validate the token's principal. Complete the OAuth flow through the gateway instead.";

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

pub(crate) type RouteError<Access, Sources> = UserCredentialRouteError<
    <Access as ServerAccessCheck>::Error,
    <Sources as AccessibleServerSources>::Error,
>;

// A FastAPI HTTPException: a typed shape for each detail these routes build
#[derive(Debug)]
pub(crate) struct HttpRefusal {
    status: StatusCode,
    detail: RefusalDetail,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum RefusalDetail {
    Message {
        error: String,
    },
    BindingEnforced {
        error: &'static str,
        error_description: &'static str,
        server_id: String,
        credential_stored: bool,
    },
}

impl RefusalDetail {
    fn error_text(&self) -> Option<&str> {
        match self {
            Self::Message { error } => Some(error.as_str()),
            Self::BindingEnforced { error, .. } => Some(*error),
        }
    }
}

impl HttpRefusal {
    pub(crate) fn new(status: StatusCode, message: &'static str) -> Self {
        Self {
            status,
            detail: RefusalDetail::Message {
                error: String::from(message),
            },
        }
    }

    pub(crate) fn from_target(error: CredentialTargetError) -> Self {
        let message = match error {
            CredentialTargetError::AdminRequired => ADMIN_REQUIRED,
            CredentialTargetError::MissingUserId => MISSING_USER_ID,
        };
        Self::new(error.status_code(), message)
    }

    pub(crate) fn from_detail(status: StatusCode, detail: BTreeMap<String, String>) -> Self {
        let error = detail.into_values().next().unwrap_or_default();
        Self {
            status,
            detail: RefusalDetail::Message { error },
        }
    }

    // ProxyCheckError's detail is {"error": <text>} and its Display writes the same text
    pub(crate) fn from_database(error: &ProxyCheckError) -> Self {
        Self {
            status: error.status_code(),
            detail: RefusalDetail::Message {
                error: error.to_string(),
            },
        }
    }

    pub(crate) fn binding_enforced(server_id: &str) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            detail: RefusalDetail::BindingEnforced {
                error: BINDING_REFUSED,
                error_description: BINDING_DESCRIPTION,
                server_id: String::from(server_id),
                credential_stored: false,
            },
        }
    }

    fn message(&self) -> String {
        match self.detail.error_text() {
            Some(text) => text.to_owned(),
            None => self
                .status
                .canonical_reason()
                .unwrap_or_default()
                .to_owned(),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum UserCredentialRouteError<AccessFailure, SourcesFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Input(#[from] InputRefusal),
    #[error("{}", .0.message())]
    Refusal(HttpRefusal),
    #[error("the per-user MCP credential could not be read or written")]
    Store(#[from] CredentialError),
    #[error(transparent)]
    Invalidate(#[from] SinkError),
    #[error("the MCP server rows could not be read")]
    Servers(#[from] McpTableError),
    #[error("the MCP server could not be resolved")]
    Lookup(#[source] ResolveError),
    #[error("the MCP server access check failed")]
    Access(#[source] AccessFailure),
    #[error("the MCP server sources could not be read")]
    Sources(#[source] SourcesFailure),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
}

#[derive(Serialize)]
struct DetailBody {
    detail: RefusalDetail,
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

impl<AccessFailure, SourcesFailure> UserCredentialRouteError<AccessFailure, SourcesFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
{
    // What a failure span receives in LiteLLM's place: the class, the status and a message with no value in it
    pub(crate) fn facts(&self) -> ExceptionFacts {
        let (class_name, status) = match self {
            Self::Input(refusal) => {
                let (class_name, refusal_status) = refusal.report();
                (class_name, Some(refusal_status))
            }
            Self::Refusal(refusal) => ("HTTPException", Some(refusal.status)),
            Self::Store(_)
            | Self::Invalidate(_)
            | Self::Servers(_)
            | Self::Lookup(_)
            | Self::Access(_)
            | Self::Sources(_)
            | Self::DefaultAuth(_) => ("Exception", None),
        };
        failure_facts(
            class_name,
            self.to_string(),
            status.as_ref().map(StatusCode::as_u16),
        )
    }
}

impl<AccessFailure, SourcesFailure> IntoResponse
    for UserCredentialRouteError<AccessFailure, SourcesFailure>
where
    AccessFailure: StdError + Send + Sync + 'static,
    SourcesFailure: StdError + Send + Sync + 'static,
{
    fn into_response(self) -> Response {
        match self {
            Self::Input(refusal) => refusal.into_response(),
            Self::Refusal(refusal) => (
                refusal.status,
                Json(DetailBody {
                    detail: refusal.detail,
                }),
            )
                .into_response(),
            internal @ (Self::Store(_)
            | Self::Invalidate(_)
            | Self::Servers(_)
            | Self::Lookup(_)
            | Self::Access(_)
            | Self::Sources(_)
            | Self::DefaultAuth(_)) => {
                tracing::error!(error = %internal, "the MCP user credential request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(InternalBody {
                        error: InternalMessage {
                            message: INTERNAL_MESSAGE,
                            error_type: INTERNAL_TYPE,
                        },
                    }),
                )
                    .into_response()
            }
        }
    }
}
