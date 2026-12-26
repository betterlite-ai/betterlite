pub(crate) mod assemble;
mod chat_target;
mod check_loggers;
mod inputs;
mod settings;
mod source;
pub(crate) mod tests;
mod tool_calls;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_router::router_compaction::armings::ArmingsError;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_tokenizer::count::error::CountError;
use thiserror::Error;

use self::assemble::parts;
use self::chat_target::{ChatTarget, Leg};
use self::check_loggers::register_check_loggers;
use self::settings::router_settings;
use crate::app::inference::completion_target::{Client, SetupError};
use crate::app::inference::router_calls::slot::chat_calls;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::router_core::RouterServices;
use crate::routing::router_core::startup::StartupServicesError;
use crate::routing::routing_timeouts::RoutingTimeoutError;
use crate::server::chat_setup::entry::RowInputs;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

#[derive(Debug, Error)]
#[error(transparent)]
pub struct TargetSetupError(SetupError);

#[derive(Debug, Error)]
pub enum RouterPortError {
    #[error("state.token_limits holds no routing Runtime")]
    MissingTokenLimits,
    #[error("the router services cannot be built: {0}")]
    Services(#[source] Box<StartupServicesError>),
    #[error("the token counter cannot be built: {0}")]
    Counter(#[source] Box<CountError>),
    #[error("the chat calls cannot be built: {0}")]
    Calls(#[source] Box<ChatCallsError>),
    #[error("the compaction arming table cannot be built: {0}")]
    Armings(#[source] Box<ArmingsError>),
    #[error("the completion target cannot be built: {0}")]
    Target(#[source] Box<TargetSetupError>),
    #[error("a config value that does not convert: {0}")]
    Timeouts(#[source] Box<RoutingTimeoutError>),
    #[error("a config value that does not convert: {0}")]
    Chains(#[source] Box<serde_json::Error>),
}

// The completion and the summary router inside its compaction adapter, which RouterCalls binds to its RouterGeneric
#[derive(Clone)]
pub struct AssembledCompletion {
    pub completion: RouterCompletion,
    pub summary: Arc<RouterSummary>,
}

// the assembled completion and the router services its selection reads, whose checks the proxy slot registers as loggers
pub(crate) struct Assembled {
    pub(crate) assembled: AssembledCompletion,
    pub(crate) services: Arc<RouterServices>,
}

// the values one router's assembly owns: the proxy's come from ServerState, a user_config router's from its own load
pub(crate) struct RouterSeam<'seam> {
    pub(crate) router: Arc<RouterHandle>,
    pub(crate) config: &'seam Config,
    // None only where the routing counter cache did not start, and then nothing cools
    pub(crate) runtime: Option<&'seam RoutingRuntime>,
    pub(crate) calls: Arc<ChatCalls>,
    // Router.cache: the usage windows and prompt affinity count in it, so a user router never reads the proxy's
    pub(crate) cache: Arc<DualCache<LocalMemoryOps>>,
    // whether the selection reads the proxy's budget limiter slot; a per-request router keeps no spend between requests, so it reads none
    pub(crate) budgets: bool,
}

// the proxy router's seam: the startup router, config.yaml, the routing Runtime and the process's one ChatCalls
pub(crate) fn proxy_seam(state: &ServerState) -> Result<RouterSeam<'_>, RouterPortError> {
    Ok(RouterSeam {
        router: Arc::clone(&state.shared.router),
        config: &state.config,
        runtime: state.token_limits.as_ref(),
        calls: chat_calls(state).map_err(|source| RouterPortError::Calls(Box::new(source)))?,
        cache: Arc::clone(&state.shared.cache),
        budgets: true,
    })
}

pub fn router_completion(state: &Arc<ServerState>) -> Result<AssembledCompletion, RouterPortError> {
    let slot = &state.shared.router_completion;
    if let Some(kept) = slot.get() {
        return Ok(kept.clone());
    }
    let built = assemble_completion(state, &proxy_seam(state)?)?;
    // add_optional_pre_call_checks puts the checks into litellm.callbacks once; a build that loses the race registers nothing
    let kept = slot.get_or_init(|| {
        register_check_loggers(state, &built.services);
        built.assembled
    });
    Ok(kept.clone())
}

// one ChatTarget type serves both legs, over the seam's ChatCalls and the config a later row resolves with
pub(crate) fn assemble_completion(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<Assembled, RouterPortError> {
    let client = Arc::new(
        Client::over_calls(state, Arc::clone(&seam.calls))
            .map_err(|source| RouterPortError::Target(Box::new(TargetSetupError(source))))?,
    );
    let rows = Arc::new(RowInputs::new(
        seam.config,
        state.shared.environment.clone(),
        Arc::clone(&seam.calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    ));
    let async_target: Arc<dyn CallTarget> = Arc::new(ChatTarget {
        client: Arc::clone(&client),
        rows: Arc::clone(&rows),
        leg: Leg::Async,
    });
    let sync_target: Arc<dyn CallTarget> = Arc::new(ChatTarget {
        client,
        rows,
        leg: Leg::Blocking,
    });
    assemble_with_targets(state, seam, async_target, sync_target)
}

fn assemble_with_targets(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    async_target: Arc<dyn CallTarget>,
    sync_target: Arc<dyn CallTarget>,
) -> Result<Assembled, RouterPortError> {
    let settings = Arc::new(router_settings(seam)?);
    let summary = Arc::new(RouterSummary::default());
    let (built_parts, services) = parts(state, seam, async_target, sync_target, &summary)?;
    let completion = RouterCompletion {
        parts: Arc::new(built_parts),
        settings,
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    };
    summary.bind(&completion);
    Ok(Assembled {
        assembled: AssembledCompletion {
            completion,
            summary,
        },
        services,
    })
}
