use std::sync::{Arc, Mutex};

use crate::agent_api::args::ResumeArgs;
use crate::agent_api::session::aagent_resume;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::{SyncRuntime, ensure_sync_context};
use crate::sync_bridge::session::SyncSession;

pub fn agent_resume<S, H, E>(
    runtime: &Arc<SyncRuntime>,
    args: ResumeArgs<S, H, E>,
) -> Result<SyncSession<S, H, E>, SyncBridgeError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
{
    ensure_sync_context("agent_resume")?;
    let session = aagent_resume(args)?;
    let session_id = session.ctx.session_id.clone();
    Ok(SyncSession {
        runtime: Arc::clone(runtime),
        session_id,
        slot: Arc::new(Mutex::new(Some(Box::new(session)))),
    })
}
