pub mod chat_setup;

use crate::alerting::bindings::AlertBindingError;
use crate::app;
use crate::middleware::request_stack;
use crate::proxy_logging::translations::error::TranslationsError;
use crate::proxy_logging::translations::registry::{install_translations, translation_registry};
use crate::routes::chat::headers::failure_headers;
use crate::routes::chat::{CallContext, chat_routes_with_call_id, streaming::ChatCalls};
use crate::routes::{self, embeddings::embedding_routes, guarded};
use crate::server::connections::{
    Background, accept_connection, configure_connection_builder, drain_connections,
    serve_connection,
};
use crate::server::filter::{ComponentRoutes, filter_route};
use crate::shutdown::build_shutdown_signal;
use crate::state::{ServerState, auth_key_lookup::Slot, logging_wiring, shared::Shared};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse as _, Response as AxumResponse};
use axum::{Extension, Json, Router, http::StatusCode};
use betterlite_config::types::Config;
use betterlite_error::envelope::{EnvelopeError, error_body_call_id};
use betterlite_logging::logging_service_events::middleware::service_events;
use betterlite_logging::logging_service_events::pipeline::PipelineError;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::{logging_success::ports::StreamAssembler, registry::CallbackRegistry};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use chat_setup::vertex_embedding::VertexEmbeddingSetupError;
use error::ChatCallsError;
use inputs::ServerInputs;
use logging_start::{SuccessInputsError, start_logging};
use parallel_limiter::error::ParallelLimiterError;
use shared_state::{SharedStateError, shared_from_startup};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::{net::TcpListener, task::JoinSet};
use tokio_util::task::TaskTracker;
const MAX_CONNECTIONS: usize = 1024;
const OUTBOUND_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    ErrorLayer {
        #[from]
        source: EnvelopeError,
    },
    #[error("failed to register {signal} handler: {source}")]
    SignalRegistration {
        signal: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("failed to bind {address}: {source}")]
    Bind {
        address: String,
        #[source]
        source: io::Error,
    },
    #[error("failed to read the listening address: {source}")]
    ListenerAddress {
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    ChatCalls {
        #[from]
        source: ChatCallsError,
    },
    #[error(transparent)]
    VertexEmbedding(#[from] VertexEmbeddingSetupError),
    #[error(transparent)]
    SharedState(#[from] SharedStateError),
    #[error(transparent)]
    Logging(#[from] PipelineError),
    #[error(transparent)]
    SuccessInputs(#[from] SuccessInputsError),
    #[error(transparent)]
    ParallelLimiter(#[from] ParallelLimiterError),
    #[error(transparent)]
    Translations(#[from] TranslationsError),
    #[error(transparent)]
    AlertBindings(#[from] AlertBindingError),
}
// what run builds before it binds: Shared from the lifespan's values and the tracker it drains at shutdown
struct Prepared {
    config: Config,
    chat: ChatExecutor,
    host: String,
    port: u16,
    shared: Arc<Shared>,
    tasks: TaskTracker,
}

async fn prepare(inputs: ServerInputs) -> Result<Prepared, ServerError> {
    let tasks = TaskTracker::new();
    let handoff = &inputs.config.sections.budget_admission_handoff;
    let reservations = !handoff.disable_budget_reservation;
    let shared = shared_from_startup(&inputs.chat, inputs.startup, &tasks, reservations).await?;
    Ok(Prepared {
        config: inputs.config,
        chat: inputs.chat,
        host: inputs.host,
        port: inputs.port,
        shared,
        tasks,
    })
}

pub async fn run(inputs: ServerInputs) -> Result<(), ServerError> {
    let prepared = prepare(inputs).await?;
    // a taken port stops startup before the application is built
    let listener = bind(&prepared.host, prepared.port).await?;
    Box::pin(launch(prepared, listener, None)).await
}

// the callbacks' start lines run on the built state before the listener accepts
async fn launch(
    prepared: Prepared,
    listener: TcpListener,
    routes: Option<ComponentRoutes>,
) -> Result<(), ServerError> {
    let config = &prepared.config;
    let shared = prepared.shared;
    let (app, state) =
        application(config, prepared.chat, Arc::clone(&shared), &prepared.tasks).await?;
    app::start(&state).await?;
    let layered = match routes {
        Some(component) => app.layer(Extension(component)),
        None => app,
    };
    let background = Background {
        outbound: shared.http.clone(),
        tasks: prepared.tasks,
    };
    let served = Box::pin(serve(layered, shared, background, &prepared.host, listener)).await;
    logging_wiring::Slot::wiring(&state)?.pipeline.stop().await;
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
    host: &str,
    listener: TcpListener,
) -> Result<(), ServerError> {
    let shutdown_signal = build_shutdown_signal()?;
    // a server started with port 0 listens on the port the kernel chose
    let bound = listener
        .local_addr()
        .map_err(|source| ServerError::ListenerAddress { source })?;
    tracing::info!(host, port = bound.port(), "betterlite server listening");
    let mut connections = JoinSet::new();
    let connection_builder = configure_connection_builder();
    // the accept loop stops on the signal flag; the signal also starts the shared shutdown
    let shutting_down = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&shutting_down);
    connections.spawn(async move {
        shutdown_signal.wait(flag).await;
        shared.shutdown.start_shutdown();
    });
    while !shutting_down.load(Ordering::Acquire) {
        while let Some(result) = connections.try_join_next() {
            if let Err(error) = result {
                tracing::error!(error = ?error, "HTTP connection task stopped");
            }
        }
        let Some((stream, remote_address)) = accept_connection(&listener).await else {
            continue;
        };
        // The set also holds the shutdown signal task, so this admits MAX_CONNECTIONS connections.
        if connections.len() > MAX_CONNECTIONS {
            tracing::warn!(address = ?remote_address, "HTTP connection limit reached");
            continue;
        }
        connections.spawn(serve_connection(
            connection_builder.clone(),
            application.clone(),
            stream,
            remote_address,
        ));
    }
    drain_connections(&mut connections).await;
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
    let calls = Arc::new(ChatCalls::new(config, Arc::clone(&executor), &state)?);
    parallel_limiter::install(&state, &calls.counter, tasks)?;
    let (events, intake_recorder) = steps::build_logging(config, &state, &shared)?;
    let shared_cache = Slot::install(&state).await.is_some();
    tracing::debug!(shared_cache, "the shared key cache is ready at startup");
    let counter = Arc::clone(&calls.counter);
    let read_through = state.model_read_through.read_through.clone();
    let error_body = &config.sections.error_body_call_id;
    let include_call_id = error_body.include_call_id_in_error_body;
    let endpoints = chat_routes_with_call_id(calls, include_call_id)?;
    let embeddings = embedding_routes(executor, vertex, read_through, state.embedding_runtimes());
    let routed = routes::router(Arc::clone(&state), endpoints, embeddings)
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

pub(crate) fn start_logging_empty(
    config: &Config,
    stream_assembler: Arc<dyn StreamAssembler>,
) -> Result<LoggingWiring, ServerError> {
    start_logging(
        config,
        CallbackRegistry::new(config.sections.callback_settings.max_callbacks),
        stream_assembler,
    )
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
    let failure = error.failure(&call.errors.redactor);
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
mod steps;
#[cfg(any(test, feature = "testing"))]
pub mod test_support;
pub(crate) mod tests;
