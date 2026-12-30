pub mod error;
mod tests;

use std::sync::Arc;

use betterlite_tokenizer::count::Counter;
use tokio_util::task::TaskTracker;

use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::v3_limiter::batch::ports::files::ProviderFileRuntime;
use crate::proxy_logging::v3_limiter::hook_ports::{HookPortInputs, hook_ports};
use crate::proxy_logging::v3_limiter::{V3LimiterInputs, v3_limiter_with_runtime};
use crate::state::ServerState;
use error::ParallelLimiterError;

// hooks/__init__.py L33: the lifespan puts the legacy handler in the one limiter slot instead
pub(crate) fn install(
    state: &ServerState,
    tokenizer: &Arc<Counter>,
    tasks: &TaskTracker,
) -> Result<(), ParallelLimiterError> {
    let sections = &state.config.sections;
    if sections.proxy_hook_selection.legacy_rate_limiting {
        return Ok(());
    }
    let shared = &state.shared;
    let settings = sections.rate_limiter_settings;
    let inputs = V3LimiterInputs {
        settings,
        health_settings: sections.dynamic_rate_limit_health.clone(),
        usage_cache: shared.proxy_logging.internal_usage_cache(),
        tasks: Arc::new(tasks.clone()),
        ports: hook_ports(port_inputs(state, tokenizer)?),
    };
    // the batch limiter reads provider input files through the same proxy and TLS policy as the chat calls
    let runtime = ProviderFileRuntime::from_config(
        &state.config,
        shared.client.clone(),
        Arc::clone(&shared.client.policy),
    );
    let limiter = v3_limiter_with_runtime(inputs, runtime);
    let factory = V3LimiterCallbacks {
        batch_store: Arc::clone(&limiter.batch_store),
        window_size: settings.window_size,
    };
    let stashes = Arc::new(RequestStashes::default());
    let set = LimiterHookSet::assemble(&factory, limiter.hook, stashes);
    shared
        .proxy_logging
        .install_limiter(set)
        .map_err(ParallelLimiterError::from)
}

// a gateway without the health counters would admit every request, so a missing counter cache stops startup
pub(crate) fn port_inputs(
    state: &ServerState,
    tokenizer: &Arc<Counter>,
) -> Result<HookPortInputs, ParallelLimiterError> {
    let routing = state
        .token_limits
        .as_ref()
        .ok_or(ParallelLimiterError::RoutingCounters)?;
    let shared = &state.shared;
    // parallel_request_limiter_v3.py L680-L690: the tag lookup reads user_api_key_cache
    let tag_cache = Arc::clone(&shared.auth_cache);
    Ok(HookPortInputs {
        router: Arc::clone(&shared.router),
        store: shared.db.clone(),
        tag_cache,
        agents: Arc::clone(&shared.agents.registry),
        tokenizer: Arc::clone(tokenizer),
        catalog: Arc::clone(&shared.model_cost.load().catalog),
        model_cost: Arc::clone(&shared.model_cost),
        failure_counters: Arc::clone(&routing.counters),
        responses_cache: Arc::clone(&shared.tool_calls),
        master_key: state.config.general_settings.master_key.is_some(),
        deadline_seconds: state.config.sections.database_failures.deadline_seconds,
    })
}
