use crate::agent_api::args::{ResumeArgs, SessionArgs, StateInput};
use crate::agent_api::error::AgentBuildError;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session::build_config;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::session_runtime::registry::harness_capabilities;
use crate::state::State;
use crate::types::{Capabilities, Harness};

pub fn aagent_session<S, H, E>(
    args: SessionArgs<S, H, E>,
) -> Result<AsyncSession<S, H, E>, AgentBuildError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
{
    let SessionArgs {
        harness,
        sandbox,
        parameters,
        proxy,
        directory,
        handler,
        endpoints,
    } = args;
    let config = build_config(harness, sandbox, parameters, &proxy, &directory)?;
    AsyncSession::new(config, handler, endpoints, None, true).map_err(AgentBuildError::Session)
}

pub fn aagent_resume<S, H, E>(
    args: ResumeArgs<S, H, E>,
) -> Result<AsyncSession<S, H, E>, AgentBuildError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
{
    let ResumeArgs {
        state,
        sandbox,
        mut parameters,
        proxy,
        directory,
        handler,
        endpoints,
    } = args;
    let resolved = match state {
        StateInput::State(loaded) => *loaded,
        StateInput::Bytes(bytes) => State::loads(&bytes).map_err(AgentBuildError::State)?,
    };
    let State {
        harness,
        native_session_id: stored_id,
        model,
        ..
    } = resolved;
    let Some(native_session_id) = stored_id.filter(|id| !id.is_empty()) else {
        return Err(AgentBuildError::NoNativeId);
    };
    if parameters.settings.model.is_none() {
        parameters.settings.model = model;
    }
    let config = build_config(harness, sandbox, parameters, &proxy, &directory)?;
    AsyncSession::new(config, handler, endpoints, Some(native_session_id), true)
        .map_err(AgentBuildError::Session)
}

#[must_use]
// ast-grep-ignore: no-one-line-functions
pub fn agent_capabilities(harness: Harness) -> Capabilities {
    harness_capabilities(harness)
}
