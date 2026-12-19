use crate::agent_api::args::{RunArgs, SessionArgs};
use crate::agent_api::error::AgentBuildError;
use crate::agent_api::stream::{AsyncEventStream, astream_agent};
use crate::cli_handler::CLIHarnessHandler;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::handlers::BaseHarnessHandler;
use crate::launcher::args::LaunchArgs;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::transformation::BaseCLIHarnessConfig;
use crate::types::Harness;

pub(super) fn stream_session<S, D>(
    args: LaunchArgs<S>,
    prompt: String,
    endpoints: ServedEndpoints,
    deep_agents: D,
) -> Result<AsyncEventStream<'static>, AgentBuildError>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    match args.harness {
        Harness::ClaudeCode => stream_cli(args, prompt, endpoints, ClaudeCodeHarnessConfig),
        Harness::Codex => stream_cli(args, prompt, endpoints, CodexHarnessConfig),
        Harness::OpenCode => stream_cli(args, prompt, endpoints, OpenCodeHarnessConfig),
        Harness::DeepAgents => astream_agent(RunArgs {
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
        }),
    }
}

fn stream_cli<S, C>(
    args: LaunchArgs<S>,
    prompt: String,
    endpoints: ServedEndpoints,
    config: C,
) -> Result<AsyncEventStream<'static>, AgentBuildError>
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
    astream_agent(RunArgs { prompt, session })
}
