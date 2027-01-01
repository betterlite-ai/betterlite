use std::future::{Ready, ready};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_logging::langfuse_settings::export::timeout_seconds;
use serde::Serialize;
use tokio::time::timeout;

use crate::error_body::json_error;
use crate::routes::with_request_timeout;
use crate::server::shared_state::SharedStateError;
use crate::state::ServerState;

pub(crate) mod probes;
mod tests;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let sections = &state.config.sections;
    let probe = sections.health_probe_policy.timeout;
    let drain = sections.health_readiness.graceful_shutdown_timeout;
    let services = timeout_seconds(&sections.langfuse_settings)
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .unwrap_or_default()
        .saturating_mul(2);
    let health = state.health.routes(state);
    router.merge(
        health.layer(from_fn(move |request: Request, next: Next| async move {
            let allowance = match request.uri().path() {
                "/health/drain" => drain,
                // GET /health budgets its probe waves after loading the request snapshot.
                "/health" => return next.run(request).await,
                "/health/test_connection" => probe,
                "/health/services" => services,
                _ => Duration::ZERO,
            };
            let deadline = Duration::from_secs(30).saturating_add(allowance);
            match timeout(deadline, next.run(request)).await {
                Ok(response) => response,
                Err(_) => json_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "request timed out",
                    "invalid_request_error",
                    "408",
                ),
            }
        })),
    )
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let health = Router::new()
        .route("/health/liveliness", get(health_liveliness))
        .route("/health/liveness", get(health_liveliness))
        .with_state(Arc::clone(state));
    router.merge(with_request_timeout(health))
}

async fn health_liveliness(State(state): State<Arc<ServerState>>) -> Response {
    if state.shared.shutdown.is_shutting_down() {
        return shutdown_health_response();
    }
    Json("I'm alive!").into_response()
}

fn shutdown_health_response() -> Response {
    let body = ShutdownBody {
        status: "shutting_down",
    };
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}

#[derive(Serialize)]
struct ShutdownBody {
    status: &'static str,
}

#[cfg_attr(test, mutants::skip)]
pub fn start(state: &Arc<ServerState>) -> Ready<Result<(), SharedStateError>> {
    if let Err(source) = &state.health.shared_status {
        return ready(Err(SharedStateError::Settings(Box::new(source.clone()))));
    }
    let sections = &state.config.sections;
    let health = &sections.health_check_settings;
    tracing::info!(
        "background_health_check_config enabled={} shared={} interval_seconds={} max_concurrency={:?} details={} health_check_routing={} model_groups={:?}",
        health.background_health_checks,
        health.use_shared_health_check,
        health.health_check_interval,
        health.health_check_concurrency,
        health.health_check_details,
        sections.cooldown_state.enable_health_check_routing,
        sections.health_probe_policy.model_groups,
    );
    ready(Ok(()))
}
