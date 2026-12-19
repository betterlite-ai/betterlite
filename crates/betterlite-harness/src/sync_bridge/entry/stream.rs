use std::sync::{Arc, Mutex};

use crate::agent_api::args::RunArgs;
use crate::agent_api::session::aagent_session;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::{SyncRuntime, ensure_sync_context};
use crate::sync_bridge::stream::{SyncEventStream, start_stream};

pub fn stream_agent<S, H, E>(
    runtime: &Arc<SyncRuntime>,
    args: RunArgs<S, H, E>,
) -> Result<SyncEventStream, SyncBridgeError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    ensure_sync_context("agent")?;
    let RunArgs {
        prompt,
        session: session_args,
    } = args;
    let session = aagent_session(session_args)?;
    let slot = Arc::new(Mutex::new(None));
    Ok(start_stream(runtime, Box::new(session), prompt, true, slot))
}
