use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use serde::Serialize;

use crate::agent_endpoints::agent_reads::features::AgentFeatureError;

// The failures GET /v1/agents/{agent_id} answers: LiteLLM's typed HTTPExceptions as plain string details, and the except branch's 500 with the error text.
#[derive(Debug, thiserror::Error)]
pub enum LookupRefusal {
    #[error(transparent)]
    Access(#[from] AgentAccessError),
    #[error("Agent '{agent_id}' is not allowed for your key/team. Contact proxy admin for access.")]
    NotAllowed { agent_id: String },
    #[error("Prisma client not initialized")]
    NoDatabase,
    #[error("Agent with ID {agent_id} not found")]
    NotFound { agent_id: String },
    #[error("{detail}")]
    Failed { detail: String },
}

impl IntoResponse for LookupRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Access(error) => text_response(error.status(), &error.to_string()),
            Self::NotAllowed { agent_id } => text_response(
                StatusCode::FORBIDDEN.as_u16(),
                &format!(
                    "Agent '{agent_id}' is not allowed for your key/team. Contact proxy admin for access."
                ),
            ),
            Self::NoDatabase => text_response(
                StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                "Prisma client not initialized",
            ),
            Self::NotFound { agent_id } => text_response(
                StatusCode::NOT_FOUND.as_u16(),
                &format!("Agent with ID {agent_id} not found"),
            ),
            Self::Failed { detail } => {
                tracing::error!("Error getting agent from db: {detail}");
                text_response(StatusCode::INTERNAL_SERVER_ERROR.as_u16(), &detail)
            }
        }
    }
}

// check_feature_access_for_user's 403 object, or the 500 the route's other failures answer.
pub fn feature_failure(error: AgentFeatureError) -> Response {
    match error {
        AgentFeatureError::Denied(feature) => (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: feature.denial(),
            }),
        )
            .into_response(),
        AgentFeatureError::Privileges => text_response(
            StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            "the admin privilege check failed",
        ),
        AgentFeatureError::Identity(source) => text_response(
            StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            &source.to_string(),
        ),
    }
}

// A 500 whose detail is the error text, for the failures LiteLLM raises before its try block.
pub fn text_failure(detail: &str) -> Response {
    text_response(StatusCode::INTERNAL_SERVER_ERROR.as_u16(), detail)
}

fn text_response(status: u16, detail: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(DetailBody { detail })).into_response()
}

#[derive(Serialize)]
struct DetailBody<'detail> {
    detail: &'detail str,
}
