use crate::agent_api::args::SessionArgs;
use crate::agent_api::error::AgentBuildError;
use crate::agent_api::session::aagent_session;
use crate::cli_handler::CLIHarnessHandler;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::handlers::BaseHarnessHandler;
use crate::launcher::LaunchedSession;
use crate::launcher::args::LaunchArgs;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::types::Harness;

impl<S, D> LaunchedSession<S, D>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    pub fn open(
        args: LaunchArgs<S>,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<Self, AgentBuildError> {
        match args.harness {
            Harness::ClaudeCode => Ok(Self::ClaudeCode(aagent_session(SessionArgs {
                harness: args.harness,
                sandbox: args.sandbox,
                parameters: args.parameters,
                proxy: args.proxy,
                directory: args.directory,
                handler: CLIHarnessHandler {
                    config: ClaudeCodeHarnessConfig,
                    private_dir: None,
                    setup: None,
                    native_id: None,
                },
                endpoints,
            })?)),
            Harness::Codex => Ok(Self::Codex(aagent_session(SessionArgs {
                harness: args.harness,
                sandbox: args.sandbox,
                parameters: args.parameters,
                proxy: args.proxy,
                directory: args.directory,
                handler: CLIHarnessHandler {
                    config: CodexHarnessConfig,
                    private_dir: None,
                    setup: None,
                    native_id: None,
                },
                endpoints,
            })?)),
            Harness::OpenCode => Ok(Self::OpenCode(aagent_session(SessionArgs {
                harness: args.harness,
                sandbox: args.sandbox,
                parameters: args.parameters,
                proxy: args.proxy,
                directory: args.directory,
                handler: CLIHarnessHandler {
                    config: OpenCodeHarnessConfig,
                    private_dir: None,
                    setup: None,
                    native_id: None,
                },
                endpoints,
            })?)),
            Harness::DeepAgents => Ok(Self::DeepAgents(aagent_session(SessionArgs {
                harness: args.harness,
                sandbox: args.sandbox,
                parameters: args.parameters,
                proxy: args.proxy,
                directory: args.directory,
                handler: deep_agents,
                endpoints,
            })?)),
        }
    }
}
