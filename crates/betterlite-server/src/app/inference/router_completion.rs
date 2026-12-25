pub(crate) mod assemble;
mod chat_target;
mod inputs;
mod settings;
mod source;
pub(crate) mod tests;
mod tool_calls;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_router::router_compaction::armings::ArmingsError;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use thiserror::Error;

use self::assemble::parts;
use self::chat_target::{ChatTarget, Leg};
use self::settings::router_settings;
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::completion_target::{Client, SetupError};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_calls::slot::chat_calls;
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::router_core::startup::StartupServicesError;
use crate::routing::routing_timeouts::RoutingTimeoutError;
use crate::server::chat_setup::entry::RowInputs;
use crate::server::error::ChatCallsError;
use crate::server::logging_start::SuccessInputsError;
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
    #[error("the attempt failure logging cannot be built: {0}")]
    Failure(#[source] Box<SuccessInputsError>),
}

// The completion and the summary router inside its compaction adapter, which RouterCalls binds to its RouterGeneric, and the attempt step its targets and RouterCalls' executors share
#[derive(Clone)]
pub struct AssembledCompletion {
    pub completion: RouterCompletion,
    pub summary: Arc<RouterSummary>,
    pub attempts: Arc<AttemptLogging>,
}

pub fn router_completion(state: &Arc<ServerState>) -> Result<AssembledCompletion, RouterPortError> {
    let slot = &state.shared.router_completion;
    if let Some(kept) = slot.get() {
        return Ok(kept.clone());
    }
    let built = build(state)?;
    Ok(slot.get_or_init(|| built).clone())
}

// one ChatTarget type serves both legs, over the process's ChatCalls and the startup inputs a later row resolves with
fn build(state: &Arc<ServerState>) -> Result<AssembledCompletion, RouterPortError> {
    let runtime = routing_runtime(state)?;
    let calls = chat_calls(state).map_err(|source| RouterPortError::Calls(Box::new(source)))?;
    let client = Arc::new(
        Client::over_calls(state, calls)
            .map_err(|source| RouterPortError::Target(Box::new(TargetSetupError(source))))?,
    );
    let rows = Arc::new(RowInputs::new(
        &state.config,
        state.shared.environment.clone(),
        Arc::clone(&state.executor.bundled_catalog),
        Arc::clone(&state.azure_runtime.composition),
    ));
    let exit = FailureExit::for_server(state)
        .map_err(|source| RouterPortError::Failure(Box::new(source)))?;
    let attempts = Arc::new(AttemptLogging {
        exit: Arc::new(exit),
    });
    let async_target: Arc<dyn CallTarget> = Arc::new(ChatTarget {
        client: Arc::clone(&client),
        rows: Arc::clone(&rows),
        attempts: Arc::clone(&attempts),
        leg: Leg::Async,
    });
    let sync_target: Arc<dyn CallTarget> = Arc::new(ChatTarget {
        client,
        rows,
        attempts: Arc::clone(&attempts),
        leg: Leg::Blocking,
    });
    assemble_with_targets(state, runtime, async_target, sync_target, attempts)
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
    attempts: Arc<AttemptLogging>,
) -> Result<AssembledCompletion, RouterPortError> {
    let settings = Arc::new(router_settings(state)?);
    let summary = Arc::new(RouterSummary::default());
    let built_parts = parts(state, runtime, async_target, sync_target, &summary)?;
    let completion = RouterCompletion {
        parts: Arc::new(built_parts),
        settings,
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    };
    summary.bind(&completion);
    Ok(AssembledCompletion {
        completion,
        summary,
        attempts,
    })
}
