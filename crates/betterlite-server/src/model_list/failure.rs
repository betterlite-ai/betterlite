use axum::response::{IntoResponse, Response};
use betterlite_anthropic::headers::HeadersError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::resolution::ResolutionError;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_server_management::model_listing::ModelListingError;

use crate::error_body::{ModelError, denial_response};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::saml_entrypoints::error::internal_error;

// How a model route ends early: LiteLLM's HTTPException detail, a listing callback's denial, or a failure logged where it happened.
pub(super) enum ListingFailure {
    Detail(ModelError),
    Denied(Box<ProxyException>),
    Internal,
}

impl IntoResponse for ListingFailure {
    fn into_response(self) -> Response {
        match self {
            Self::Detail(error) => error.into_response(),
            Self::Denied(exception) => denial_response(&exception),
            Self::Internal => internal_error(),
        }
    }
}

impl From<ModelError> for ListingFailure {
    fn from(error: ModelError) -> Self {
        Self::Detail(error)
    }
}

impl From<ModelListingError> for ListingFailure {
    fn from(error: ModelListingError) -> Self {
        Self::Detail(ModelError::Detail(error.status(), error.to_string()))
    }
}

impl From<LookupError> for ListingFailure {
    fn from(error: LookupError) -> Self {
        tracing::error!(%error, "the router's deployments could not be read");
        Self::Internal
    }
}

impl From<HeadersError> for ListingFailure {
    fn from(error: HeadersError) -> Self {
        tracing::error!(%error, "the model listing timestamp could not be written");
        Self::Internal
    }
}

impl From<ResolutionError> for ListingFailure {
    fn from(error: ResolutionError) -> Self {
        tracing::error!(%error, "the deployment's provider could not be resolved");
        Self::Internal
    }
}

// a listing callback's ProxyException is its own answer; any other callback failure is logged and answered 500
pub(super) fn callback_outcome<T>(outcome: Result<T, ProxyHookError>) -> Result<T, ListingFailure> {
    match outcome {
        Ok(kept) => Ok(kept),
        Err(ProxyHookError::Proxy(exception)) => Err(ListingFailure::Denied(exception)),
        Err(error) => {
            tracing::error!(%error, "model listing callback failed");
            Err(ListingFailure::Internal)
        }
    }
}
