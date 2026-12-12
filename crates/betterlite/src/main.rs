use betterlite::collector::{
    Cli, CollectorBootstrap, CollectorLifecycle, Invocation, PendingHandler, PendingLifecycle,
    environment_log_level, init_logging, invocation, missing_config_error, run_collector,
    stop_signal,
};
use betterlite_config::loader::startup::process_environment;
use betterlite_server::server::component::{Startup, startup};
use betterlite_server::server::run;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::collector::server::SpendEventHandler;
use clap::Parser as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::runtime::Builder;

#[cfg_attr(test, mutants::skip)]
fn serve(config: &Path, host: &str, port: u16) -> ExitCode {
    let Some(Startup {
        runtime,
        config: server_config,
        chat,
    }) = startup(config)
    else {
        return ExitCode::FAILURE;
    };
    match runtime.block_on(run(
        server_config,
        chat,
        host,
        port,
        Arc::new(PythonHooks::new(Some(config.to_path_buf()))),
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = ?error, "server stopped with an error");
            ExitCode::FAILURE
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn collector_command<L>(
    address: Option<&str>,
    lifecycle: &mut L,
    handler: Arc<dyn SpendEventHandler>,
) -> ExitCode
where
    L: CollectorLifecycle,
{
    let environment = process_environment();
    init_logging(environment_log_level(&environment));
    let Ok(bootstrap) = CollectorBootstrap::load(&environment, address).inspect_err(|error| {
        tracing::error!(%error, "the collector settings could not be loaded");
    }) else {
        return ExitCode::FAILURE;
    };
    let Ok(runtime) = Builder::new_multi_thread()
        .enable_all()
        .build()
        .inspect_err(|error| {
            tracing::error!(%error, "the collector runtime could not be built");
        })
    else {
        return ExitCode::FAILURE;
    };
    let stop = async {
        if let Err(error) = stop_signal().await {
            tracing::error!(%error, "the collector stop signals could not be registered");
        }
    };
    match runtime.block_on(run_collector(lifecycle, handler, &bootstrap, stop)) {
        Ok(_report) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "collector stopped with an error");
            ExitCode::FAILURE
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn main() -> ExitCode {
    match invocation(Cli::parse()) {
        Invocation::Serve { config, host, port } => serve(&config, &host, port),
        Invocation::Collector { address } => {
            let handler: Arc<dyn SpendEventHandler> = Arc::new(PendingHandler);
            collector_command(address.as_deref(), &mut PendingLifecycle, handler)
        }
        Invocation::MissingConfig => missing_config_error().exit(),
    }
}
