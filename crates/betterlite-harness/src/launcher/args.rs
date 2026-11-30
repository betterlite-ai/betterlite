use std::path::PathBuf;

use crate::agent_api::args::{ResumeArgs, RunArgs, SessionArgs, StateInput};
use crate::cli_handler::CLIHarnessHandler;
use crate::session::SessionParameters;
use crate::session::routing::ProxySettings;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::types::Harness;

pub struct LaunchArgs<S> {
    pub harness: Harness,
    pub sandbox: S,
    pub parameters: SessionParameters,
    pub proxy: ProxySettings,
    pub directory: PathBuf,
}

pub struct ResumeLaunch<S> {
    pub state: StateInput,
    pub sandbox: S,
    pub parameters: SessionParameters,
    pub proxy: ProxySettings,
    pub directory: PathBuf,
}

pub(crate) fn cli_handler<C>(config: C) -> CLIHarnessHandler<C> {
    CLIHarnessHandler {
        config,
        private_dir: None,
        setup: None,
        native_id: None,
    }
}

pub(crate) fn session_args<S, H>(
    args: LaunchArgs<S>,
    handler: H,
    endpoints: ServedEndpoints,
) -> SessionArgs<S, H, ServedEndpoints> {
    SessionArgs {
        harness: args.harness,
        sandbox: args.sandbox,
        parameters: args.parameters,
        proxy: args.proxy,
        directory: args.directory,
        handler,
        endpoints,
    }
}

pub(crate) fn run_args<S, H>(
    args: LaunchArgs<S>,
    prompt: String,
    handler: H,
    endpoints: ServedEndpoints,
) -> RunArgs<S, H, ServedEndpoints> {
    RunArgs {
        prompt,
        session: session_args(args, handler, endpoints),
    }
}

pub(crate) fn resume_args<S, H>(
    args: ResumeLaunch<S>,
    handler: H,
    endpoints: ServedEndpoints,
) -> ResumeArgs<S, H, ServedEndpoints> {
    ResumeArgs {
        state: args.state,
        sandbox: args.sandbox,
        parameters: args.parameters,
        proxy: args.proxy,
        directory: args.directory,
        handler,
        endpoints,
    }
}
