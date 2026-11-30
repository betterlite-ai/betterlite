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
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::state::State;
use crate::types::Harness;

impl<S, D> LaunchedSession<S, D>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    pub fn resume(
        args: ResumeLaunch<S>,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<Self, AgentBuildError> {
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
        match harness {
            Harness::ClaudeCode => Ok(Self::ClaudeCode(aagent_resume(ResumeArgs {
                state: loaded.state,
                sandbox: loaded.sandbox,
                parameters: loaded.parameters,
                proxy: loaded.proxy,
                directory: loaded.directory,
                handler: CLIHarnessHandler {
                    config: ClaudeCodeHarnessConfig,
                    private_dir: None,
                    setup: None,
                    native_id: None,
                },
                endpoints,
            })?)),
            Harness::Codex => Ok(Self::Codex(aagent_resume(ResumeArgs {
                state: loaded.state,
                sandbox: loaded.sandbox,
                parameters: loaded.parameters,
                proxy: loaded.proxy,
                directory: loaded.directory,
                handler: CLIHarnessHandler {
                    config: CodexHarnessConfig,
                    private_dir: None,
                    setup: None,
                    native_id: None,
                },
                endpoints,
            })?)),
            Harness::OpenCode => Ok(Self::OpenCode(aagent_resume(ResumeArgs {
                state: loaded.state,
                sandbox: loaded.sandbox,
                parameters: loaded.parameters,
                proxy: loaded.proxy,
                directory: loaded.directory,
                handler: CLIHarnessHandler {
                    config: OpenCodeHarnessConfig,
                    private_dir: None,
                    setup: None,
                    native_id: None,
                },
                endpoints,
            })?)),
            Harness::DeepAgents => Ok(Self::DeepAgents(aagent_resume(ResumeArgs {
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
}
