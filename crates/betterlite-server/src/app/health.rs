use std::future::{Ready, ready};
use std::path::Path;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_logging::langfuse_settings::export::timeout_seconds;
use betterlite_server_management::model_deprecation::clock::SystemClock;
use futures_util::{FutureExt as _, TryFutureExt as _};
use serde::Serialize;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::error_body::json_error;
use crate::health_cycle::rss::{format_rss_mb, measure_process};
use crate::health_shared::background::{BackgroundHealthLoop, SAVE_DEADLINE, background_loop};
use crate::health_shared::cache::RedisHealthCache;
use crate::health_shared::database_probe::ShutdownSleeper;
use crate::health_shared::error::SharedHealthSettingsError;
use crate::health_shared::manager::SharedHealthCheckManager;
use crate::health_shared::settings::SharedHealthSettings;
use crate::routes::with_request_timeout;
use crate::routing::cooldown_state::health_writer::health_writer;
use crate::server::shared_state::SharedStateError;
use crate::state::ServerState;
use crate::state::health::{BackgroundTask, background_probe, health_rows};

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
            timeout(deadline, next.run(request))
                .await
                .unwrap_or_else(|_elapsed| {
                    json_error(
                        StatusCode::REQUEST_TIMEOUT,
                        "request timed out",
                        "invalid_request_error",
                        "408",
                    )
                })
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
    if !health.background_health_checks || health.health_check_interval <= 0 {
        return ready(Ok(()));
    }
    let mut background = state
        .health
        .background
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if background.is_some() {
        tracing::warn!(
            "background_health_check_loop_overlap_detected existing_loop_active=true interval_seconds={} max_concurrency={:?} shared={}",
            health.health_check_interval,
            health.health_check_concurrency,
            health.use_shared_health_check,
        );
        return ready(Ok(()));
    }
    let manager = match shared_manager(state) {
        Ok(manager) => manager,
        Err(SharedHealthSettingsError::Environment(source)) => {
            return ready(Err(SharedStateError::Settings(Box::new(source))));
        }
    };
    *background = Some(spawn(state, manager));
    ready(Ok(()))
}

fn shared_manager(
    state: &ServerState,
) -> Result<Option<Arc<SharedHealthCheckManager>>, SharedHealthSettingsError> {
    let settings = &state.config.sections.health_check_settings;
    let usage = state.shared.redis.usage.as_ref();
    let Some(redis) = usage.filter(|_| settings.use_shared_health_check) else {
        return Ok(None);
    };
    let ttl = SharedHealthSettings::resolve(&state.shared.environment)?;
    let cache = RedisHealthCache {
        cache: Arc::clone(redis),
    };
    Ok(Some(Arc::new(SharedHealthCheckManager::new(
        Some(Arc::new(cache)),
        ttl,
        Arc::new(SystemClock),
        state.health.tasks.clone(),
    ))))
}

fn spawn(
    state: &Arc<ServerState>,
    manager: Option<Arc<SharedHealthCheckManager>>,
) -> BackgroundTask {
    let settings = &state.config.sections.health_check_settings;
    let server = &state.health.tasks;
    let (probe, deployments) = background_probe(state);
    // Closing this tracker stops the loop without closing the server to other jobs during drain.
    let tasks = TaskTracker::new();
    let sleeper = ShutdownSleeper {
        shutdown: Arc::clone(&state.shared.shutdown),
        server: server.clone(),
        tasks: tasks.clone(),
    };
    let cycle = BackgroundHealthLoop {
        interval_seconds: settings.health_check_interval,
        details: settings.health_check_details,
        max_concurrency: settings.health_check_concurrency,
        manager,
        probe: Arc::new(probe),
        deployments: Some(Arc::new(deployments)),
        results: Arc::clone(&state.health.results),
        store: health_rows(state),
        lock: Some(Arc::clone(&state.shared.model_sync.spend_lock)),
        health_state: health_writer(state),
        clock: Arc::new(SystemClock),
        save_deadline: SAVE_DEADLINE,
        tasks,
    };
    server
        .spawn(run(cycle, sleeper, settings.use_shared_health_check))
        .map_err(Arc::new)
        .boxed()
        .shared()
}

async fn run(
    cycle: BackgroundHealthLoop<HealthCheckRows, RedisLockCache>,
    sleeper: ShutdownSleeper,
    shared: bool,
) {
    let tasks = cycle.tasks.clone();
    let metrics = measure_process(&tasks, Path::new("/proc/self/status")).await;
    if sleeper.shutdown.is_shutting_down() || sleeper.server.is_closed() {
        return;
    }
    tracing::info!(
        "background_health_check_loop_started interval_seconds={} max_concurrency={:?} shared={} details={} thread_count={} rss_mb={}",
        cycle.interval_seconds,
        cycle.max_concurrency,
        shared,
        cycle.details,
        metrics.thread_count,
        format_rss_mb(metrics.rss_mb),
    );
    if cycle.manager.is_some() {
        tracing::info!("Initialized shared health check manager");
    }
    background_loop(cycle, sleeper).await;
    tasks.close();
    tasks.wait().await;
}
