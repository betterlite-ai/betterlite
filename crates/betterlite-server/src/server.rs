pub mod chat_setup;

use self::{inputs::ServerInputs, shared_state::shared_from_startup};
use crate::app::callbacks::telemetry;
use crate::app::{self, inference::router_calls::router_calls, management::memory_sso};
use crate::proxy_logging::translations::error::TranslationsError;
use crate::proxy_logging::translations::registry::{
    install_translations, translation_registry, translations,
};
use crate::routes::chat::{CallContext, chat_routes_with_call_id, headers::failure_headers};
use crate::routes::{self, embeddings::embedding_routes, guarded};
use crate::server::connections::{Background, Bound, serve_until_stopped};
use crate::server::filter::{ComponentRoutes, filter_route};
use crate::server::listener::{ListenerOptions, Listening};
use crate::state::{ServerState, auth_key_lookup::Slot, logging_wiring, shared::Shared};
use crate::{middleware::request_stack, shutdown::build_shutdown_signal};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse as _, Response as AxumResponse};
use axum::{Extension, Json, Router, http::StatusCode};
use betterlite_config::types::Config;
use betterlite_error::envelope::error_body_call_id;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GlobalSkipFlags;
use betterlite_logging::logging_service_events::middleware::service_events;
use betterlite_logging::registry::live::LiveLoggers;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::provider_error::ErrorBodyKind;
use betterlite_provider::provider::Provider;
use betterlite_server_guardrails::guardrail_dispatch::held_loggers::ClassLoggers;
use std::{sync::Arc, sync::atomic::AtomicBool, time::Duration};
use tokio::{net::TcpListener, task::JoinSet};
use tokio_util::task::TaskTracker;

pub type ServerError = startup_error::ServerError;

const MAX_CONNECTIONS: usize = 1024;
const OUTBOUND_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

// what run builds before it binds: Shared from the lifespan's values and the tracker it drains at shutdown
struct Prepared {
    config: Config,
    chat: ChatExecutor,
    host: String,
    port: u16,
    listener: ListenerOptions,
    shared: Arc<Shared>,
    tasks: TaskTracker,
}

async fn prepare(inputs: ServerInputs) -> Result<Prepared, ServerError> {
    let tasks = TaskTracker::new();
    let handoff = &inputs.config.sections.budget_admission_handoff;
    let reservations = !handoff.disable_budget_reservation;
    let shared = shared_from_startup(
        &inputs.config,
        &inputs.chat,
        inputs.startup,
        &tasks,
        reservations,
    )
    .await?;
    Ok(Prepared {
        config: inputs.config,
        chat: inputs.chat,
        host: inputs.host,
        port: inputs.port,
        listener: inputs.listener,
        shared,
        tasks,
    })
}

impl Prepared {
    // Preserve early port conflicts on plain HTTP. HTTPS has to validate the identity first.
    async fn bind_plain(&self) -> Result<Option<TcpListener>, ServerError> {
        if self.listener.tls.is_some() {
            Ok(None)
        } else {
            bind(&self.host, self.port).await.map(Some)
        }
    }
}

pub async fn run(inputs: ServerInputs) -> Result<(), ServerError> {
    let prepared = prepare(inputs).await?;
    let listener = prepared.bind_plain().await?;
    Box::pin(launch(prepared, listener, None)).await
}

// the callbacks' start lines run on the built state before the listener accepts
async fn launch(
    prepared: Prepared,
    listener: Option<TcpListener>,
    routes: Option<ComponentRoutes>,
) -> Result<(), ServerError> {
    let config = &prepared.config;
    let shared = prepared.shared;
    let (app, state) =
        application(config, prepared.chat, Arc::clone(&shared), &prepared.tasks).await?;
    let served = async {
        let listening =
            Listening::prepare(&prepared.listener, Arc::clone(&shared.in_flight)).await?;
        let socket = match listener {
            Some(bound) => bound,
            None => bind(&prepared.host, prepared.port).await?,
        };
        let bound = Bound {
            host: &prepared.host,
            socket,
            listening,
        };
        app::start(&state).await?;
        telemetry::start(&state);
        // The ROI gateway holds a weak reference, so keep the router alive while serving.
        let gateway = Arc::new(match routes {
            Some(component) => app.layer(Extension(component)),
            None => app,
        });
        shared.roi_gateway.install(&gateway);
        let background = Background {
            outbound: shared.http.clone(),
            tasks: prepared.tasks,
        };
        Box::pin(serve(Router::clone(&gateway), shared, background, bound)).await
    }
    .await;
    if let Some(runtime) = state.shared.pass_through_logging.get() {
        runtime.stop_workers().await;
    } else {
        tracing::debug!("[LoggingWorker] atexit: No queue initialized");
    }
    logging_wiring::Slot::wiring(&state)?.pipeline.stop().await;
    telemetry::stop(&state).await;
    served
}

async fn bind(host: &str, port: u16) -> Result<TcpListener, ServerError> {
    let address = format!("{host}:{port}");
    TcpListener::bind((host, port))
        .await
        .map_err(|source| ServerError::Bind { address, source })
}

async fn serve(
    application: Router,
    shared: Arc<Shared>,
    background: Background,
    bound: Bound<'_>,
) -> Result<(), ServerError> {
    let shutdown_signal = build_shutdown_signal()?;
    // a server started with port 0 listens on the port the kernel chose
    let address = bound
        .socket
        .local_addr()
        .map_err(|source| ServerError::ListenerAddress { source })?;
    let host = bound.host;
    tracing::info!(host, port = address.port(), "betterlite server listening");
    let shutting_down = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&shutting_down);
    let signalled = Arc::clone(&shared.shutdown);
    let mut signals = JoinSet::new();
    signals.spawn(async move {
        shutdown_signal.wait(flag).await;
        signalled.start_shutdown();
    });
    serve_until_stopped(
        bound.socket,
        application,
        bound.listening,
        &shutting_down,
        &shared.shutdown,
    )
    .await;
    // Recycling does not wake the process signal handler.
    signals.shutdown().await;
    background.drain().await;
    Ok(())
}

pub(crate) async fn application(
    config: &Config,
    chat: ChatExecutor,
    shared: Arc<Shared>,
    tasks: &TaskTracker,
) -> Result<(Router, Arc<ServerState>), ServerError> {
    let (state, executor, vertex) = steps::build_state(config, chat, &shared, tasks).await?;
    install_translations(&state.shared.proxy_logging, translation_registry(&state)?)?;
    let calls = state.chat_calls()?;
    parallel_limiter::install(&state, &calls.counter, tasks)?;
    let (events, intake_recorder) = steps::build_logging(config, &state, &shared)?;
    let shared_cache = Slot::install(&state).await.is_some();
    tracing::debug!(shared_cache, "the shared key cache is ready at startup");
    let counter = Arc::clone(&calls.counter);
    let read_through = state.model_read_through.read_through.clone();
    let error_body = &config.sections.error_body_call_id;
    let include_call_id = error_body.include_call_id_in_error_body;
    let llm_router = router_calls(&state)?;
    let endpoints = chat_routes_with_call_id(calls, include_call_id)?
        .layer(from_fn(telemetry::request::authenticated));
    let embeddings = embedding_routes(executor, vertex, read_through, state.embedding_runtimes());
    memory_sso::generation::load(&state).await?;
    let routed = routes::router(Arc::clone(&state), endpoints, embeddings, &llm_router)
        .layer(Extension(counter))
        .layer(Extension(tasks.clone()))
        .layer(Extension(Arc::clone(&shared.python_hooks)));
    let stacked = request_stack::wrap(
        routed.route_layer(from_fn(filter_route)),
        &config.sections.request_size_limit,
        &config.sections.security_headers,
    );
    let app = guarded(stacked, config, &shared)
        .layer(Extension(intake_recorder))
        .layer(from_fn_with_state(events, service_events));
    Ok((app, state))
}

// init_guardrails_v2 appends the held guardrails to litellm.callbacks after load_config added the configured loggers
fn held_guardrail_loggers(
    config: &Config,
    state: &ServerState,
) -> Result<Arc<dyn LiveLoggers>, ServerError> {
    let registry = translations(&state.shared.proxy_logging).ok_or(TranslationsError::Missing)?;
    let skip = &config.sections.guardrail_message_skip;
    Ok(Arc::new(ClassLoggers {
        classes: Arc::clone(&state.shared.guardrails.classes),
        translations: registry,
        global_flags: GlobalSkipFlags {
            skip_system_message: skip.skip_system_message,
            skip_tool_message: skip.skip_tool_message,
        },
    }))
}

#[derive(serde::Serialize)]
pub(crate) struct ErrorBody {
    pub(crate) error: ErrorObject,
}

#[derive(serde::Serialize)]
pub(crate) struct ErrorObject {
    pub(crate) message: String,
    #[serde(rename = "type")]
    pub(crate) error_type: Option<String>,
    pub(crate) param: Option<String>,
    pub(crate) code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider_specific_fields: Option<RouterErrorFields>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) litellm_call_id: Option<String>,
}

#[derive(serde::Serialize)]
pub(crate) struct RouterErrorFields {
    pub(crate) error: String,
}

pub(crate) fn failure(
    error: &ChatError,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> AxumResponse {
    let error_body = deployment.map_or(ErrorBodyKind::Structured, Provider::error_body);
    let failure = error.failure(&call.errors.redactor, error_body);
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let redactor = &call.errors.redactor;
    let message = redactor.redact_internal_details(&error.to_string());
    call.errors
        .log_normalized_error(error, &message, status.as_u16());
    let provider_specific_fields =
        matches!(error, ChatError::UnknownModel { .. }).then(|| RouterErrorFields {
            error: message.clone(),
        });
    let body = ErrorBody {
        error: ErrorObject {
            message,
            error_type: Some(redactor.redact_internal_details(&failure.error_type)),
            param: failure
                .param
                .map(|param| redactor.redact_internal_details(&param)),
            code: status.as_u16().to_string(),
            provider_specific_fields,
            litellm_call_id: error_body_call_id(call.include_in_body, Some(call.id))
                .map(str::to_owned),
        },
    };
    let headers = failure_headers(Some(error), None, call.id, deployment);
    (status, headers, Json(body)).into_response()
}

pub mod component;
pub(crate) mod connections;
pub mod error;
pub mod filter;
pub mod inputs;
pub mod listener;
pub mod logging_start;
pub mod parallel_limiter;
pub(crate) mod render;
pub mod shared_state;
pub mod startup_error;
pub(crate) mod steps;
#[cfg(any(test, feature = "testing"))]
pub mod test_support;
pub(crate) mod tests;
