use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_error::envelope::DetailBody;
use serde::Serialize;

use super::joins::JoinError;
use crate::agent_credentials::error::AgentCredentialsError;
use crate::agent_endpoints::agent_reads::convert::AgentConvertError;
use crate::agent_endpoints::agent_reads::features::AgentFeatureError;
use crate::agent_endpoints::search::rank::{AgentSearchErrorDetail, AgentSearchRouteError};

// The failures GET /v1/agents answers after its typed steps, each with LiteLLM's status and detail.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ListingRefusal {
    #[error(transparent)]
    Feature(#[from] AgentFeatureError),
    #[error(transparent)]
    Access(#[from] AgentAccessError),
    #[error(transparent)]
    Search(#[from] AgentSearchRouteError),
    #[error(transparent)]
    Redact(#[from] AgentCredentialsError),
    #[error(transparent)]
    Convert(#[from] AgentConvertError),
    #[error(transparent)]
    Join(#[from] JoinError),
    #[error("the caller identity could not be read")]
    Identity(#[source] serde_json::Error),
}

impl IntoResponse for ListingRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Feature(error) => feature_response(error),
            Self::Access(error) => (
                StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(DetailBody {
                    detail: error.to_string(),
                }),
            )
                .into_response(),
            Self::Search(AgentSearchRouteError::Http(error)) => {
                let code = StatusCode::from_u16(error.status_code)
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                (
                    code,
                    Json(DetailBody::<AgentSearchErrorDetail>::from(&error)),
                )
                    .into_response()
            }
            Self::Search(AgentSearchRouteError::Embedding {
                status_code: code,
                detail,
            }) => (
                StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(DetailBody { detail }),
            )
                .into_response(),
            Self::Redact(source) => internal_failure(&source.to_string()),
            Self::Convert(source) => internal_failure(&source.to_string()),
            Self::Join(source) => internal_failure(&source.to_string()),
            Self::Identity(source) => internal_failure(&source.to_string()),
        }
    }
}

// check_feature_access_for_user's 403 object, or the route's unexpected-error wrapper around the failures around it.
fn feature_response(error: AgentFeatureError) -> Response {
    match error {
        AgentFeatureError::Denied(feature) => (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: feature.denial(),
            }),
        )
            .into_response(),
        AgentFeatureError::Privileges => {
            internal_failure(&AgentFeatureError::Privileges.to_string())
        }
        AgentFeatureError::Identity(source) => internal_failure(&source.to_string()),
    }
}

// LiteLLM's except branch: the error is logged and answered as {"detail": {"error": "Internal server error: ..."}}.
pub(crate) fn internal_failure(detail: &str) -> Response {
    tracing::error!("litellm.proxy.agent_endpoints.get_agents(): Exception occurred - {detail}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(DetailBody {
            detail: WrappedDetail {
                error: format!("Internal server error: {detail}"),
            },
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct WrappedDetail {
    error: String,
}
