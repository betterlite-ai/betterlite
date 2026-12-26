pub(crate) mod assemble;
mod check_loggers;
mod inputs;
mod settings;
mod source;
pub(crate) mod tests;
mod tool_calls;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_router::router_compaction::armings::ArmingsError;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use thiserror::Error;

use self::assemble::{parts, routing_adapter};
use self::check_loggers::register_check_loggers;
use self::inputs::Inputs;
use self::settings::router_settings;
use crate::app::inference::completion_target::targets::{SdkAsyncTarget, SdkBlockingTarget};
use crate::app::inference::completion_target::{Client, SetupError};
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::router_core::RouterServices;
use crate::routing::router_core::startup::StartupServicesError;
use crate::routing::routing_timeouts::RoutingTimeoutError;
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

// the assembled parts and the router services its selection reads, whose checks log only once the slot keeps the completion
struct Assembled {
    completion: RouterCompletion,
    summary: Arc<RouterSummary>,
    services: Arc<RouterServices>,
}

pub fn router_completion(state: &Arc<ServerState>) -> Result<AssembledCompletion, RouterPortError> {
    let slot = &state.shared.router_completion;
    if let Some(kept) = slot.get() {
        return Ok(kept.clone());
    }
    let built = build(state)?;
    // add_optional_pre_call_checks puts the checks into litellm.callbacks once; a build that loses the race registers nothing
    let kept = slot.get_or_init(|| {
        register_check_loggers(state, &built.services);
        AssembledCompletion {
            completion: built.completion,
            summary: built.summary,
        }
    });
    Ok(kept.clone())
}

// the live router's selection port and the tokenizer it counts with, which a routing preview's complexity ports read
pub(crate) struct RoutingPorts {
    pub(crate) routing: RoutingAdapter,
    pub(crate) counter: Arc<Counter>,
}

pub(crate) fn routing_ports(state: &Arc<ServerState>) -> Result<RoutingPorts, RouterPortError> {
    let inputs = Inputs::load(state)?;
    let routing = routing_adapter(state, routing_runtime(state)?, &inputs)?;
    Ok(RoutingPorts {
        routing,
        counter: inputs.counter,
    })
}

fn build(state: &Arc<ServerState>) -> Result<Assembled, RouterPortError> {
    let runtime = routing_runtime(state)?;
    let client = Arc::new(
        Client::from_server(state)
            .map_err(|source| RouterPortError::Target(Box::new(TargetSetupError(source))))?,
    );
    let async_target: Arc<dyn CallTarget> = Arc::new(SdkAsyncTarget {
        client: Arc::clone(&client),
    });
    let sync_target: Arc<dyn CallTarget> = Arc::new(SdkBlockingTarget { client });
    assemble_with_targets(state, runtime, async_target, sync_target)
}

fn routing_runtime(state: &ServerState) -> Result<&RoutingRuntime, RouterPortError> {
    state
        .token_limits
        .as_ref()
        .ok_or(RouterPortError::MissingTokenLimits)
}

fn assemble_with_targets(
    state: &Arc<ServerState>,
    runtime: &RoutingRuntime,
    async_target: Arc<dyn CallTarget>,
    sync_target: Arc<dyn CallTarget>,
) -> Result<Assembled, RouterPortError> {
    let settings = Arc::new(router_settings(state)?);
    let summary = Arc::new(RouterSummary::default());
    let (built_parts, services) = parts(state, runtime, async_target, sync_target, &summary)?;
    let completion = RouterCompletion {
        parts: Arc::new(built_parts),
        settings,
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    };
    summary.bind(&completion);
    Ok(Assembled {
        completion,
        summary,
        services,
    })
}
