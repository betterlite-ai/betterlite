use std::sync::Arc;

use crate::agent_api::args::RunArgs;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::SyncRuntime;
use crate::sync_bridge::stream::SyncEventStream;

pub mod resume;
pub mod run;
pub mod session;
pub mod stream;

pub enum AgentOutput {
    Result(RunResult),
    Stream(SyncEventStream),
}

pub fn agent<S, H, E>(
    runtime: &Arc<SyncRuntime>,
    args: RunArgs<S, H, E>,
    stream: bool,
) -> Result<AgentOutput, SyncBridgeError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    if stream {
        return stream::stream_agent(runtime, args).map(AgentOutput::Stream);
    }
    run::run_agent(runtime, args).map(AgentOutput::Result)
}
