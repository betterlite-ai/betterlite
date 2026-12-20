use crate::agent_api::args::{ResumeArgs, StateInput};
use crate::agent_api::error::AgentBuildError;
use crate::agent_api::session::aagent_resume;
use crate::cli_handler::CLIHarnessHandler;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::handlers::BaseHarnessHandler;
use crate::launcher::LaunchedSession;
use crate::launcher::args::ResumeLaunch;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::state::State;
use crate::transformation::BaseCLIHarnessConfig;
use crate::types::Harness;

pub(super) fn resume_session<S, D>(
    args: ResumeLaunch<S>,
    endpoints: ServedEndpoints,
    deep_agents: D,
) -> Result<LaunchedSession<S, D>, AgentBuildError>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    let (loaded, harness) = decoded(args)?;
    match harness {
        Harness::ClaudeCode => Ok(LaunchedSession::ClaudeCode(resume_cli(
            loaded,
            endpoints,
            ClaudeCodeHarnessConfig,
        )?)),
        Harness::Codex => Ok(LaunchedSession::Codex(resume_cli(
            loaded,
            endpoints,
            CodexHarnessConfig,
        )?)),
        Harness::OpenCode => Ok(LaunchedSession::OpenCode(resume_cli(
            loaded,
            endpoints,
            OpenCodeHarnessConfig,
        )?)),
        Harness::DeepAgents => Ok(LaunchedSession::DeepAgents(aagent_resume(ResumeArgs {
            state: loaded.state,
            sandbox: loaded.sandbox,
            parameters: loaded.parameters,
            proxy: loaded.proxy,
            directory: loaded.directory,
            handler: deep_agents,
            endpoints,
        })?)),
    }
}

// the bytes are parsed here and reach aagent_resume as a State, so they are parsed once
fn decoded<S>(args: ResumeLaunch<S>) -> Result<(ResumeLaunch<S>, Harness), AgentBuildError> {
    let state = match args.state {
        StateInput::State(state) => *state,
        StateInput::Bytes(bytes) => State::loads(&bytes).map_err(AgentBuildError::State)?,
    };
    let harness = state.harness;
    let loaded = ResumeLaunch {
        state: StateInput::State(Box::new(state)),
        sandbox: args.sandbox,
        parameters: args.parameters,
        proxy: args.proxy,
        directory: args.directory,
    };
    Ok((loaded, harness))
}

fn resume_cli<S, C>(
    args: ResumeLaunch<S>,
    endpoints: ServedEndpoints,
    config: C,
) -> Result<AsyncSession<S, CLIHarnessHandler<C>, ServedEndpoints>, AgentBuildError>
where
    S: Sandbox + Clone + Send + 'static,
    C: BaseCLIHarnessConfig + Send + Sync + 'static,
    C::StreamState: Send,
{
    let handler = CLIHarnessHandler {
        config,
        private_dir: None,
        setup: None,
        native_id: None,
    };
    aagent_resume(ResumeArgs {
        state: args.state,
        sandbox: args.sandbox,
        parameters: args.parameters,
        proxy: args.proxy,
        directory: args.directory,
        handler,
        endpoints,
    })
}
