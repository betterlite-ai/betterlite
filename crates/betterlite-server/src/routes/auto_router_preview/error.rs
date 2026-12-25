use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_core::api::request_principal_metadata::error::RequestPrincipalMetadataError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_server_inference::auto_router_preview::error::RoutingTestError;
use betterlite_server_inference::router_preview_validation::error::PreviewError;
use betterlite_server_management::model_management::error::DependencyError;
use betterlite_server_management::model_write_fields::error::{Detail, Rejection};

use crate::error_body::denial_response;
use crate::routes::router_preview_validation::refusal_response;
use crate::routing::auto_router_preview::error::PreviewRouteError;

#[derive(Debug, thiserror::Error)]
pub(super) enum TestRoutingError {
    #[error(transparent)]
    Test(#[from] RoutingTestError),
    #[error("the caller's model access rule cannot be built: {}", .0.message)]
    Rule(Box<ProxyException>),
    #[error(transparent)]
    Lookup(#[from] LookupError),
    #[error(transparent)]
    Checks(#[from] CentralChecksError),
    #[error("the scoped actor does not convert to principal facts: {0}")]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Principal(#[from] RequestPrincipalMetadataError),
    // the hook reads whatever dialect the surface produced, and a message no dialect parses fails the hook
    #[error("Could not route this prompt: {0}")]
    Messages(#[source] serde_json::Error),
    #[error("Could not route this prompt: {0}")]
    Route(#[from] PreviewRouteError),
    #[error(transparent)]
    Listing(#[from] DependencyError),
}

impl From<PreviewError> for TestRoutingError {
    fn from(error: PreviewError) -> Self {
        Self::Test(RoutingTestError::Preview(error))
    }
}

impl TestRoutingError {
    // a classifier, plugin or config failure is caller input under test, so it answers 400 rather than 500
    pub(super) fn response(self) -> Response {
        match self {
            Self::Test(RoutingTestError::Preview(PreviewError::Body(issue))) => {
                issue.typed(&[]).into_response()
            }
            Self::Test(error) => refusal_response(error.rejection()),
            Self::Rule(exception) => denial_response(&exception),
            Self::Checks(CentralChecksError::Failure(failure)) => {
                denial_response(as_proxy_exception(&failure).exception())
            }
            Self::Checks(CentralChecksError::Proxy(exception)) => denial_response(&exception),
            Self::Messages(_) => unrouted(&self),
            Self::Route(
                PreviewRouteError::Config(_)
                | PreviewRouteError::NoMarker
                | PreviewRouteError::CacheAware
                | PreviewRouteError::Registration(_)
                | PreviewRouteError::Semantic(_)
                | PreviewRouteError::Pipeline(_),
            ) => unrouted(&self),
            Self::Route(
                PreviewRouteError::NoStrategies
                | PreviewRouteError::NoRouter
                | PreviewRouteError::Encode(_)
                | PreviewRouteError::Load(_)
                | PreviewRouteError::Ports(_)
                | PreviewRouteError::Claims,
            )
            | Self::Lookup(_)
            | Self::Encode(_)
            | Self::Principal(_)
            | Self::Listing(_) => {
                tracing::error!(error = %self, "Auto router routing test failed");
                refusal_response(Rejection {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    detail: Detail::Message("Internal Server Error".to_owned()),
                })
            }
        }
    }
}

fn unrouted(error: &TestRoutingError) -> Response {
    tracing::warn!(%error, "Auto router routing test failed");
    refusal_response(Rejection {
        status: StatusCode::BAD_REQUEST,
        detail: Detail::Error(error.to_string()),
    })
}
