pub mod chat_setup;

use crate::admission_control::in_flight::InFlightRequests;
use crate::admission_control::{AdmissionControl, AdmissionStack};
use crate::api::request_intake::IntakeServiceEventRecorder;
use crate::app::inference::native_compaction;
use crate::middleware::request_root_paths::RootPaths;
use crate::middleware::request_stack;
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes;
use crate::routes::chat::CallContext;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::headers::failure_headers;
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::embeddings::embedding_routes;
use crate::server::connections::{
    Background, accept_connection, configure_connection_builder, drain_connections,
    serve_connection,
};
use crate::server::filter::filter_route;
use crate::shutdown::build_shutdown_signal;
use crate::state::ServerState;
use axum::http::StatusCode;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse as _, Response as AxumResponse};
use axum::{Extension, Json, Router};
use betterlite_bedrock::credentials::chain::ChainError;
use betterlite_config::types::Config;
use betterlite_error::envelope::EnvelopeError;
use betterlite_error::envelope::error_body_call_id;
use betterlite_logging::logging_service_events::middleware::{ServiceEventState, service_events};
use betterlite_logging::logging_service_events::pipeline::PipelineError;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_server_management::python_hooks::PythonHooks;
use chat_setup::provider_call::Runtimes;
use chat_setup::vertex_embedding::vertex_chat_runtime;
use chat_setup::vertex_embedding::{VertexEmbeddingSetupError, vertex_embedding_calls};
use error::ChatCallsError;
use logging_start::{SuccessInputsError, start_logging};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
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
    #[error("the AWS credential chain cannot be built")]
    AwsCredentials {
        #[source]
        source: ChainError,
    },
    #[error(transparent)]
    Logging(#[from] PipelineError),
    #[error(transparent)]
    SuccessInputs(#[from] SuccessInputsError),
}
pub async fn run(
    config: Config,
    chat: ChatExecutor,
    host: &str,
    port: u16,
    python_hooks: Arc<PythonHooks>,
) -> Result<(), ServerError> {
    let listener = bind(host, port).await?;
    // a taken port stops startup before the application is built
    Box::pin(run_with_listener_and_hooks(
        config,
        chat,
        listener,
        host,
        python_hooks,
    ))
    .await
}

#[cfg(test)]
pub async fn run_with_listener(
    config: Config,
    chat: ChatExecutor,
    listener: TcpListener,
    host: &str,
) -> Result<(), ServerError> {
    run_with_listener_and_hooks(
        config,
        chat,
        listener,
        host,
        Arc::new(PythonHooks::new(None)),
    )
    .await
}

pub async fn run_with_listener_and_hooks(
    config: Config,
    chat: ChatExecutor,
    listener: TcpListener,
    host: &str,
    python_hooks: Arc<PythonHooks>,
) -> Result<(), ServerError> {
    let shutting_down = Arc::new(AtomicBool::new(false));
    let outbound = chat.client.clone();
    let tasks = TaskTracker::new();
    let registry = CallbackRegistry::new(config.sections.callback_settings.max_callbacks);
    let stream_assembler = Arc::new(ChatStreamAssembler);
    let logging = start_logging(&config, registry, stream_assembler)?;
    let events = ServiceEventState {
        pipeline: Arc::clone(&logging.pipeline),
        call_id: resolve_call_id,
    };
    let pipeline = Arc::clone(&logging.pipeline);
    let intake_recorder: Arc<IntakeServiceEventRecorder> = Arc::new(move |event| {
        pipeline.record(event);
    });
    let app = application(
        &config,
        chat,
        Arc::clone(&shutting_down),
        &tasks,
        python_hooks,
    )?
    .layer(Extension(intake_recorder))
    .layer(from_fn_with_state(events, service_events));
    let background = Background { outbound, tasks };
    let served = Box::pin(serve(app, shutting_down, background, host, listener)).await;
    logging.pipeline.stop().await;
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
    shutting_down: Arc<AtomicBool>,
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
    connections.spawn(shutdown_signal.wait(Arc::clone(&shutting_down)));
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

pub(crate) fn application(
    config: &Config,
    chat: ChatExecutor,
    shutting_down: Arc<AtomicBool>,
    tasks: &TaskTracker,
    python_hooks: Arc<PythonHooks>,
) -> Result<Router, ServerError> {
    let shared = shared_state::shared_from_process(&chat)
        .map_err(|source| ServerError::AwsCredentials { source })?;
    let vertex = vertex_embedding_calls(config, &chat, tasks, &shared.aws_credentials)?;
    let vertex_chat = vertex_chat_runtime(config, &chat, tasks, &shared.aws_credentials)?;
    let mut installed = chat;
    installed.vertex_chat = vertex_chat;
    let executor = Arc::new(installed);
    let state = Arc::new(ServerState::new(config, Arc::clone(&executor), shared));
    let calls = Arc::new(ChatCalls::new(config, Arc::clone(&executor), &state)?);
    let counter = Arc::clone(&calls.counter);
    let read_through = state.model_read_through.read_through.clone();
    let include_call_id = config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let endpoints = chat_routes_with_call_id(calls, include_call_id)?;
    let runtimes = Runtimes {
        anthropic: None,
        regional: state.regional_runtime.runtime.as_ref().ok(),
        self_hosted: state.self_hosted_runtime.runtime.as_ref().ok(),
        subscription: Some(&state.subscription_runtime),
        azure: &state.azure_runtime.composition,
    };
    let embeddings = embedding_routes(executor, vertex, read_through, runtimes);
    let routed =
        routes::router_with_hooks(state, shutting_down, endpoints, embeddings, python_hooks)
            .layer(Extension(counter))
            .layer(Extension(tasks.clone()));
    let stacked = request_stack::wrap(
        routed.route_layer(from_fn(filter_route)),
        &config.sections.request_size_limit,
        &config.sections.security_headers,
    );
    Ok(guarded(stacked, config))
}

fn guarded(stacked: Router, config: &Config) -> Router {
    let registry = Arc::new(CollectorRegistry::default());
    let admission =
        AdmissionControl::from_settings(&config.sections.admission_control, Arc::clone(&registry));
    let stack = AdmissionStack {
        admission: Arc::new(admission),
        in_flight: Arc::new(InFlightRequests::new(registry)),
    };
    let admitted = stack.wrap(stacked);
    let root_wrapped = match RootPaths::from_settings(&config.sections.request_root_paths) {
        Some(paths) => paths.wrap(admitted),
        None => admitted,
    };
    let scalar_root = config.sections.request_root_paths.server_root_path.clone();
    native_compaction::install(root_wrapped, scalar_root)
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
pub(crate) mod render;
pub(crate) mod shared_state;
#[cfg(any(test, feature = "testing"))]
pub mod test_support;
mod tests;
