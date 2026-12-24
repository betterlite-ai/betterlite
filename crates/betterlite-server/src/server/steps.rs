use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::types::Config;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_service_events::middleware::ServiceEventState;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_openai::chat::execution::ChatExecutor;
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use super::ServerError;
use super::chat_setup::vertex_embedding::{vertex_chat_runtime, vertex_embedding_calls};
use super::logging_start::{register_budget_logger, start_logging};
use crate::api::request_intake::IntakeServiceEventRecorder;
use crate::pre_call::rewrites::resolve_call_id;
use crate::proxy_logging::adapters::builtin::{BuiltinHookInputs, builtin_hooks};
use crate::proxy_logging::adapters::prompt_cache::prompt_cache_hook;
use crate::proxy_logging::adapters::skills::skills_hook;
use crate::proxy_logging::session_hooks::{SessionHookInputs, session_hooks};
use crate::proxy_logging::startup::register_callback_loggers;
use crate::routing::budget_windows::PeriodParser;
use crate::routing::routing_baselines::AutoRouterBaselineCache;
use crate::routing::routing_budgets;
use crate::routing::routing_value_store::wall_clock;
use crate::state::shared::Shared;
use crate::state::{ServerState, logging_wiring};

type VertexEmbedding = Option<Arc<dyn EmbeddingCall>>;

pub(super) async fn build_state(
    config: &Config,
    mut chat: ChatExecutor,
    shared: &Arc<Shared>,
    tasks: &TaskTracker,
) -> Result<(Arc<ServerState>, Arc<ChatExecutor>, VertexEmbedding), ServerError> {
    let vertex = vertex_embedding_calls(config, &chat, tasks, &shared.aws_credentials)?;
    chat.vertex_chat = vertex_chat_runtime(config, &chat, tasks, &shared.aws_credentials)?;
    let executor = Arc::new(chat);
    let state = Arc::new(ServerState::new(
        config,
        Arc::clone(&executor),
        Arc::clone(shared),
    ));
    start_limits(&state, tasks).await;
    Ok((state, executor, vertex))
}

// the routing budget limiter and the token limit counters run on the tracker the shutdown closes and waits
#[cfg_attr(test, mutants::skip)]
pub(crate) async fn start_limits(state: &Arc<ServerState>, tasks: &TaskTracker) {
    let now = i64::try_from((state.executor.clock)())
        .ok()
        .and_then(DateTime::from_timestamp_secs)
        .unwrap_or(DateTime::UNIX_EPOCH);
    let database = state.cost_service.service.as_ref().map_or_else(
        |_error| TimeZoneDatabase::none(),
        |service| service.database.clone(),
    );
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

// proxy_server adds the one model_max_budget_limiter to litellm.callbacks at import, before load_config adds a configured callback
pub(super) fn build_logging(
    config: &Config,
    state: &Arc<ServerState>,
    shared: &Shared,
) -> Result<(ServiceEventState, Arc<IntakeServiceEventRecorder>), ServerError> {
    let logging = &state.shared.proxy_logging;
    logging.install_builtin_hooks(builtin_hooks(builtin_inputs(config, state)))?;
    let settings = &config.sections.callback_settings;
    let resolver = state.callback_loggers.resolver();
    let mut registry =
        CallbackRegistry::new(settings.max_callbacks).with_resolver(Arc::clone(&resolver));
    let registration = shared.budget.register(&mut registry);
    tracing::debug!(?registration, "model max budget limiter registration");
    register_callback_loggers(&mut registry, settings)?;
    register_budget_logger(state, &mut registry);
    // _add_proxy_hooks appends after the configured callbacks, the limiter first, then PROXY_HOOKS order
    logging.register_limiter_loggers(&mut registry);
    logging.register_builtin_loggers(&mut registry);
    // LoggingWiring registers only the service list, where an absent logger warrants a warning.
    registry = registry.with_resolver(Arc::new(ServiceCallbacks(resolver)));
    let built_logging = start_logging(state, registry, Arc::clone(&shared.stream_assembler))?;
    let wiring = logging_wiring::Slot::install(state, built_logging);
    let events = ServiceEventState {
        pipeline: Arc::clone(&wiring.pipeline),
        call_id: resolve_call_id,
    };
    let intake_recorder: Arc<IntakeServiceEventRecorder> =
        Arc::new(move |event| wiring.pipeline.record(event));
    Ok((events, intake_recorder))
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

struct ServiceCallbacks(Arc<dyn LoggerResolver>);

impl LoggerResolver for ServiceCallbacks {
    fn resolve(
        &self,
        name: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        let logger = self.0.resolve(name, params)?;
        if logger.is_none() {
            tracing::warn!(service_callback = %name, "service callback is not installed");
        }
        Ok(logger)
    }
}
