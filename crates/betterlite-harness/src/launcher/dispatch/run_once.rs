use crate::agent_api::args::{RunArgs, SessionArgs};
use crate::agent_api::error::AgentRunError;
use crate::agent_api::run::arun_agent;
use crate::cli_handler::CLIHarnessHandler;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::events::RunResult;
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
    pub async fn run_once(
        args: LaunchArgs<S>,
        prompt: String,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<RunResult, AgentRunError> {
        match args.harness {
            Harness::ClaudeCode => {
                arun_agent(RunArgs {
                    prompt,
                    session: SessionArgs {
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
                    },
                })
                .await
            }
            Harness::Codex => {
                arun_agent(RunArgs {
                    prompt,
                    session: SessionArgs {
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
                    },
                })
                .await
            }
            Harness::OpenCode => {
                arun_agent(RunArgs {
                    prompt,
                    session: SessionArgs {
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
                    },
                })
                .await
            }
            Harness::DeepAgents => {
                arun_agent(RunArgs {
                    prompt,
                    session: SessionArgs {
                        harness: args.harness,
                        sandbox: args.sandbox,
                        parameters: args.parameters,
                        proxy: args.proxy,
                        directory: args.directory,
                        handler: deep_agents,
                        endpoints,
                    },
                })
                .await
            }
        }
    }
}
