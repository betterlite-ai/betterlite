use std::sync::{Arc, PoisonError};

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::types::Config;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_logging::logging_service_events::middleware::ServiceEventState;
use betterlite_logging::registry::live::set_live_loggers;
use betterlite_openai::chat::execution::ChatExecutor;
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
use crate::routing::routing_baselines::AutoRouterBaselineCache;
use crate::state::shared::Shared;
use crate::state::{ServerState, audit_sink, logging_wiring};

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
    // the V2 arms need the runtime, so its build error stops startup before any callback resolves a name
    if let Err(error) = &state.callback_loggers.runtime {
        return Err(ServerError::TelemetryRuntime(Arc::clone(error)));
    }
    // the audit writes run on the tracker the shutdown closes and waits, so they finish before the process does
    audit_sink::Slot::install(&state, tasks).await;
    Ok((state, executor, vertex))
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
