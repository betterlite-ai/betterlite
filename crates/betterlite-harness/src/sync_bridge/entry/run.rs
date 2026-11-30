use std::sync::Arc;

use crate::agent_api::args::RunArgs;
use crate::agent_api::run::arun_agent;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::{SyncRuntime, ensure_sync_context};

pub fn run_agent<S, H, E>(
    runtime: &Arc<SyncRuntime>,
    args: RunArgs<S, H, E>,
) -> Result<RunResult, SyncBridgeError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    ensure_sync_context("agent")?;
    let outcome = runtime.run("agent", arun_agent(args))?;
    outcome.map_err(SyncBridgeError::Run)
}
