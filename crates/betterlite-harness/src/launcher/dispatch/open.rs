use crate::agent_api::args::SessionArgs;
use crate::agent_api::error::AgentBuildError;
use crate::agent_api::session::aagent_session;
use crate::cli_handler::CLIHarnessHandler;
use crate::launcher::args::LaunchArgs;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::transformation::BaseCLIHarnessConfig;

pub(super) fn open_cli<S, C>(
    args: LaunchArgs<S>,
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
    aagent_session(SessionArgs {
        harness: args.harness,
        sandbox: args.sandbox,
        parameters: args.parameters,
        proxy: args.proxy,
        directory: args.directory,
        handler,
        endpoints,
    })
}
