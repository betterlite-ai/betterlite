use std::sync::{Arc, PoisonError};

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::types::Config;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_core::api::request_setup_options::CallbackVarsDecryption;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::logging_service_events::middleware::ServiceEventState;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::logger_runtime::types::{CallbackHooks, V2Logger};
use betterlite_logging::registry::live::set_live_loggers;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::SpanProcessor as _;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use super::ServerError;
use super::chat_setup::vertex_embedding::{vertex_chat_runtime, vertex_embedding_calls};
use super::held_guardrail_loggers;
use super::logging_start::{fill_registry, start_logging};
use crate::api::request_intake::IntakeServiceEventRecorder;
use crate::pre_call::rewrites::resolve_call_id;
use crate::proxy_logging::adapters::builtin::{BuiltinHookInputs, builtin_hooks};
use crate::proxy_logging::adapters::prompt_cache::prompt_cache_hook;
use crate::proxy_logging::adapters::skills::skills_hook;
use crate::proxy_logging::session_hooks::{SessionHookInputs, session_hooks};
use crate::routing::budget_windows::PeriodParser;
use crate::routing::routing_baselines::AutoRouterBaselineCache;
use crate::routing::routing_budgets;
use crate::routing::routing_value_store::wall_clock;
use crate::state::request_intake::tenant::LiveTenantDestinations;
use crate::state::shared::Shared;
use crate::state::{ServerState, logging_wiring};

type VertexEmbedding = Option<Arc<dyn EmbeddingCall>>;

struct TenantCipher(Arc<DbCipher>);

impl CallbackVarsDecryption for TenantCipher {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        let Ok(Json::Object(plain)) = self.0.decrypt(&Json::Object(metadata.clone())) else {
            return metadata.clone();
        };
        plain
    }
}

pub(super) async fn build_state(
    config: &Config,
    mut chat: ChatExecutor,
    shared: &Arc<Shared>,
    tasks: &TaskTracker,
) -> Result<(Arc<ServerState>, Arc<ChatExecutor>, VertexEmbedding), ServerError> {
    let vertex = vertex_embedding_calls(config, &chat, tasks, &shared.aws_credentials)?;
    chat.vertex_chat = vertex_chat_runtime(config, &chat, tasks, shared)?;
    let executor = Arc::new(chat);
    let mut built = ServerState::new(config, Arc::clone(&executor), Arc::clone(shared));
    if let Ok(Some(runtime)) = &built.callback_loggers.runtime {
        let cipher = stored_cipher(config.general_settings.cipher.clone());
        built.auth_admission.destinations = Some(Arc::new(LiveTenantDestinations::new(
            config,
            shared,
            Arc::clone(runtime),
            TenantCipher(cipher),
        )));
    }
    let state = Arc::new(built);
    start_limits(&state, tasks).await;
    Ok((state, executor, vertex))
}

// the routing budget limiter and the token limit counters run on the tracker the shutdown closes and waits
#[cfg_attr(test, mutants::skip)]
pub(crate) async fn start_limits(state: &Arc<ServerState>, tasks: &TaskTracker) {
    let (now, database) = routing_budgets::period_inputs(state);
    let parser = PeriodParser {
        now,
        timezone: None,
        database: &database,
    };
    routing_budgets::install(state, tasks, parser, wall_clock()).await;
    if let Some(runtime) = &state.token_limits {
        runtime.start(tasks, Arc::downgrade(state));
    }
}

// the logging wiring reads the one registry start made, filled before the router is built
pub(super) fn build_logging(
    config: &Config,
    state: &Arc<ServerState>,
    shared: &Shared,
) -> Result<(ServiceEventState, Arc<IntakeServiceEventRecorder>), ServerError> {
    let logging = &state.shared.proxy_logging;
    logging.install_builtin_hooks(builtin_hooks(builtin_inputs(config, state)))?;
    fill_registry(config, state)?;
    state.callback_loggers.select_provider();
    let held = held_guardrail_loggers(config, state)?;
    set_live_loggers(
        &mut state
            .shared
            .callbacks
            .write()
            .unwrap_or_else(PoisonError::into_inner),
        held,
    );
    let built_logging = start_logging(
        state,
        Arc::clone(&state.shared.callbacks),
        Arc::clone(&shared.stream_assembler),
    )?;
    let wiring = logging_wiring::Slot::install(state, built_logging);
    let events = ServiceEventState {
        pipeline: Arc::clone(&wiring.pipeline),
        call_id: resolve_call_id,
    };
    let intake_recorder: Arc<IntakeServiceEventRecorder> =
        Arc::new(move |event| wiring.pipeline.record(event));
    Ok((events, intake_recorder))
}

pub(crate) async fn stop_logging(state: &Arc<ServerState>) -> Result<(), ServerError> {
    if let Some(workers) = state.shared.pass_through_logging.get() {
        workers.stop_workers().await;
    } else {
        tracing::debug!("[LoggingWorker] atexit: No queue initialized");
    }
    logging_wiring::Slot::wiring(state)?.pipeline.stop().await;
    let Ok(Some(runtime)) = &state.callback_loggers.runtime else {
        return Ok(());
    };
    let mut drains = JoinSet::new();
    // Publication only clones a provider from one of the registered or constructed loggers.
    let _published = runtime
        .published
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    drain_providers(runtime, &mut drains);
    // Admission also owns a cache of destination processors used to check deliverability.
    let admission = runtime
        .fan_out
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fan_out
        .take();
    if let Some(filter) = admission {
        drains.spawn_blocking(move || filter.shutdown());
    }
    while let Some(result) = drains.join_next().await {
        if !matches!(result, Ok(Ok(()))) {
            tracing::error!(?result, "OpenTelemetry shutdown failed");
        }
    }
    Ok(())
}

fn drain_providers(runtime: &LoggerRuntime, drains: &mut JoinSet<OTelSdkResult>) {
    // Catalog aliases and the generic fallback share the factory loggers' providers.
    let mut loggers = runtime
        .loggers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(registered) = runtime.registered.registered_v2_logger() {
        let entry = V2Logger::from_callback(&registered);
        if !loggers
            .iter()
            .any(|logger| Arc::ptr_eq(&logger.callback, &entry.callback))
        {
            loggers.push(Arc::new(entry));
        }
    }
    let sdk = runtime.sdk_provider.clone();
    drains.spawn_blocking(move || sdk.shutdown());
    for logger in loggers {
        drain_logger(&logger, drains);
    }
}

fn drain_logger(logger: &V2Logger, drains: &mut JoinSet<OTelSdkResult>) {
    let tracer = logger.provider.clone();
    drains.spawn_blocking(move || tracer.shutdown());
    let (metrics, logs) = logger.recorder_providers.clone();
    if let Some(meter) = metrics {
        drains.spawn_blocking(move || meter.shutdown());
    }
    if let Some(events) = logs {
        drains.spawn_blocking(move || events.shutdown());
    }
    let Some(hooks) = &logger.hooks else {
        return;
    };
    let telemetry = match hooks {
        CallbackHooks::Generic(callback) => &callback.logger,
        CallbackHooks::Langfuse(callback) => &callback.inner,
        CallbackHooks::LangfuseContent(callback) => &callback.inner.inner,
    };
    for provider in telemetry.drain_tenant_providers() {
        drains.spawn_blocking(move || provider.shutdown());
    }
}

// the PROXY_HOOKS objects LiteLLM builds at import, over the server's own caches, router and agents
fn builtin_inputs(config: &Config, state: &Arc<ServerState>) -> BuiltinHookInputs {
    let usage_cache = state.shared.proxy_logging.internal_usage_cache();
    let router = Arc::clone(&state.shared.router);
    let agents = Arc::clone(&state.shared.agents.registry);
    let environment: Arc<dyn EnvironmentLookup> = Arc::new(state.shared.environment.clone());
    let session = session_hooks(SessionHookInputs {
        usage_cache: Arc::clone(&usage_cache),
        router: Arc::clone(&router),
        agents: Arc::clone(&agents),
        environment: Arc::clone(&environment),
        sensitive_data_routing: config.sections.sensitive_data_routing,
    });
    BuiltinHookInputs {
        prompt_cache_hook: prompt_cache_hook(Arc::clone(&usage_cache)),
        autorouter_baseline_cache: AutoRouterBaselineCache(Arc::clone(&usage_cache)),
        usage_cache,
        router,
        agents,
        environment,
        session_hooks: session,
        skills_hook: skills_hook(state),
    }
}
