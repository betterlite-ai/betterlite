use axum::response::Response;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::signing::error::SigningError;

use crate::passthrough_route_helpers::target_url::TargetUrlError;
use crate::saml_entrypoints::error::internal_error;

use super::headers::HeaderError;

// Every way the two signing routes fail after their checks; LiteLLM lets the same failures escape as a 500.
#[derive(Debug, thiserror::Error)]
pub(super) enum RouteFailure {
    #[error(transparent)]
    Credentials(#[from] CredentialError),
    #[error(transparent)]
    Signing(#[from] SigningError),
    #[error(transparent)]
    Target(#[from] TargetUrlError),
    #[error(transparent)]
    Headers(#[from] HeaderError),
    #[error("the request body could not be serialized: {0}")]
    Serialize(#[source] serde_json::Error),
}

#[must_use]
pub(super) fn failure_response(error: &RouteFailure) -> Response {
    tracing::error!(error = %error, "the AWS pass-through request could not be prepared");
    internal_error()
}
