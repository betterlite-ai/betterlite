use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::model_write_fields::error::{Detail, Rejection};

use crate::router_preview_validation::error::PreviewError;

#[derive(Debug, thiserror::Error)]
pub enum RoutingTestError {
    #[error(transparent)]
    Preview(#[from] PreviewError),
    #[error("{}", CommonProxyErrors::NoLlmRouter.as_str())]
    NoRouter,
    #[error("Saved auto router belongs to a different team")]
    ForeignTeam,
    #[error("Saved deployment is not a complexity auto router")]
    NotComplexity,
    #[error(
        "The router made no decision for this prompt. Check that at least one tier has a model."
    )]
    NoDecision,
}

impl RoutingTestError {
    #[must_use]
    pub fn rejection(&self) -> Rejection {
        let message = self.to_string();
        let (status, detail) = match self {
            Self::Preview(source) => return source.rejection(),
            Self::NoRouter => (StatusCode::INTERNAL_SERVER_ERROR, Detail::Error(message)),
            Self::ForeignTeam => (StatusCode::FORBIDDEN, Detail::Message(message)),
            Self::NotComplexity => (StatusCode::BAD_REQUEST, Detail::Message(message)),
            Self::NoDecision => (StatusCode::BAD_REQUEST, Detail::Error(message)),
        };
        Rejection { status, detail }
    }
}
