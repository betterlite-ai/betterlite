mod tests;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::auth_headers::Settings;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::multiprocess::MultiprocessError;
use betterlite_prometheus::multiprocess::collector::MultiProcessCollector;
use betterlite_prometheus::scrape_endpoint::ScrapeSource;
use betterlite_prometheus::scrape_endpoint::app::make_metrics_app;

// LiteLLM's _METRICS_MOUNT and the two forms get_route_path can take for it
const METRICS_MOUNT: &str = "/metrics";
const METRICS_PREFIX: &str = "/metrics/";

// what the authenticator reports when it refuses: LiteLLM reads getattr(e, "message", str(e))
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct MetricsAuthError {
    pub message: String,
}

// user_api_key_auth reads the body, so an authenticator returns the request the inner app serves, body replayed
#[async_trait]
pub trait MetricsAuthenticator: Send + Sync {
    async fn authenticate(&self, request: Request<Body>)
    -> Result<Request<Body>, MetricsAuthError>;
}

#[derive(Clone)]
pub struct PrometheusAuthMiddleware {
    pub require_auth: bool,
    pub authenticator: Arc<dyn MetricsAuthenticator>,
}

impl PrometheusAuthMiddleware {
    // litellm_settings.require_auth_for_metrics_endpoint: auth runs unless the config says false
    #[must_use]
    pub fn new(settings: &Settings, authenticator: Arc<dyn MetricsAuthenticator>) -> Self {
        Self {
            require_auth: settings.metrics_required,
            authenticator,
        }
    }
}

// _is_metrics_route: the route path is the mount itself or anything below it, and /metricsfoo is neither
#[must_use]
pub fn is_metrics_route(route_path: &str) -> bool {
    if route_path == METRICS_MOUNT {
        return true;
    }
    route_path.starts_with(METRICS_PREFIX)
}

// the layer LiteLLM adds between CORS and billable metrics: it acts on the metrics mount alone
pub async fn prometheus_auth(
    State(middleware): State<PrometheusAuthMiddleware>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !is_metrics_route(request.uri().path()) || !middleware.require_auth {
        return next.run(request).await;
    }
    match middleware.authenticator.authenticate(request).await {
        Ok(authenticated) => next.run(authenticated).await,
        Err(error) => unauthorized(&error.message),
    }
}

// LiteLLM's answer: a JSON string naming the failure and the setting that turns the check off
fn unauthorized(error_message: &str) -> Response {
    let message = format!(
        "Unauthorized access to metrics endpoint: {error_message} To allow unauthenticated access, set \
         `litellm_settings.require_auth_for_metrics_endpoint: false` in your proxy_config.yaml."
    );
    (StatusCode::UNAUTHORIZED, Json(message)).into_response()
}

// _mount_metrics_endpoint: the multiprocess folder when the proxy has one, else the registry, under /metrics
pub fn metrics_router(
    registry: Arc<CollectorRegistry>,
    multiproc_dir: Option<&Path>,
) -> Result<Router, MultiprocessError> {
    let source = match multiproc_dir {
        Some(directory) => ScrapeSource::Multiprocess(MultiProcessCollector::new(directory)?),
        None => ScrapeSource::Registry(registry),
    };
    Ok(Router::new().nest_service(METRICS_MOUNT, make_metrics_app(source)))
}
