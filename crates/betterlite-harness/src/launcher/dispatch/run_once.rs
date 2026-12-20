use crate::agent_api::args::{RunArgs, SessionArgs};
use crate::agent_api::error::AgentRunError;
use crate::agent_api::run::arun_agent;
use crate::cli_handler::CLIHarnessHandler;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::launcher::args::LaunchArgs;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::transformation::BaseCLIHarnessConfig;
use crate::types::Harness;

pub(super) async fn run_session<S, D>(
    args: LaunchArgs<S>,
    prompt: String,
    endpoints: ServedEndpoints,
    deep_agents: D,
) -> Result<RunResult, AgentRunError>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    match args.harness {
        Harness::ClaudeCode => run_cli(args, prompt, endpoints, ClaudeCodeHarnessConfig).await,
        Harness::Codex => run_cli(args, prompt, endpoints, CodexHarnessConfig).await,
        Harness::OpenCode => run_cli(args, prompt, endpoints, OpenCodeHarnessConfig).await,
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

async fn run_cli<S, C>(
    args: LaunchArgs<S>,
    prompt: String,
    endpoints: ServedEndpoints,
    config: C,
) -> Result<RunResult, AgentRunError>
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
    let session = SessionArgs {
        harness: args.harness,
        sandbox: args.sandbox,
        parameters: args.parameters,
        proxy: args.proxy,
        directory: args.directory,
        handler,
        endpoints,
    };
    arun_agent(RunArgs { prompt, session }).await
}
