use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_error::envelope::DetailBody;

use crate::agent_endpoints::agent_reads::features::AgentFeatureError;

// The failures GET /v1/agents/{agent_id} answers: LiteLLM's typed HTTPExceptions as plain string details, and the except branch's 500 with the error text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LookupRefusal {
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
        let (status, detail) = match self {
            Self::Access(error) => (
                StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                error.to_string(),
            ),
            Self::NotAllowed { agent_id } => (
                StatusCode::FORBIDDEN,
                format!(
                    "Agent '{agent_id}' is not allowed for your key/team. Contact proxy admin for access."
                ),
            ),
            Self::NoDatabase => (
                StatusCode::INTERNAL_SERVER_ERROR,
                String::from("Prisma client not initialized"),
            ),
            Self::NotFound { agent_id } => (
                StatusCode::NOT_FOUND,
                format!("Agent with ID {agent_id} not found"),
            ),
            Self::Failed { detail } => {
                tracing::error!("Error getting agent from db: {detail}");
                (StatusCode::INTERNAL_SERVER_ERROR, detail)
            }
        };
        (
            status,
            Json(DetailBody {
                detail: detail.as_str(),
            }),
        )
            .into_response()
    }
}

// check_feature_access_for_user's 403 object, or the 500 the route's other failures answer.
pub(crate) fn feature_failure(error: AgentFeatureError) -> Response {
    match error {
        AgentFeatureError::Denied(feature) => (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: feature.denial(),
            }),
        )
            .into_response(),
        AgentFeatureError::Privileges => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody {
                detail: "the admin privilege check failed",
            }),
        )
            .into_response(),
        AgentFeatureError::Identity(source) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody {
                detail: source.to_string(),
            }),
        )
            .into_response(),
    }
}
