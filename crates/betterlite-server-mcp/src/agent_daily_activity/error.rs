use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::management_rbac::FeatureAccessError;

use super::ports::{FeatureError, StoreError};

#[derive(Debug, thiserror::Error)]
pub enum AgentActivityError {
    #[error(transparent)]
    Feature(#[from] FeatureError),
    #[error(transparent)]
    Access(#[from] AgentAccessError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl AgentActivityError {
    #[must_use]
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Feature(feature) => feature.status_code(),
            Self::Access(access) => {
                StatusCode::from_u16(access.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            }
            Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for AgentActivityError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        match self {
            Self::Feature(FeatureAccessError::Disabled(feature)) => (
                status,
                Json(DetailBody {
                    detail: feature.denial(),
                }),
            )
                .into_response(),
            Self::Feature(FeatureAccessError::Privileges(never)) => match never {},
            Self::Access(_) | Self::Store(_) => (
                status,
                Json(DetailBody {
                    detail: self.to_string(),
                }),
            )
                .into_response(),
        }
    }
}
