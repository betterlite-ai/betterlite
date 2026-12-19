use betterlite::lifespan::ports::RealProxyServe;
use betterlite::proxy_cli::args::Cli;
use betterlite::proxy_cli::deps::{CliIo, production_parts};
use betterlite::proxy_cli::run_cli;
use betterlite_config::loader::startup::{load_config, process_environment};
use clap::Parser as _;
use std::env;
use std::io;
use std::iter::once;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::runtime::Builder;

// the proxy and its collector subcommand both run through run_cli with the production lifespan parts
#[cfg_attr(test, mutants::skip)]
fn main() -> ExitCode {
    let parts = production_parts(Arc::new(RealProxyServe));
    let mut args = Vec::new();
    for argument in env::args_os().skip(1) {
        let Ok(text) = argument.into_string() else {
            tracing::error!("a command line argument is not valid UTF-8");
            return ExitCode::from(2);
        };
        args.push(text);
    }
    let mut environment = process_environment();
    // a config file that cannot load exits 1 with the loader's JSON line, which names the category and no values
    let parsed = Cli::try_parse_from(once("litellm".to_owned()).chain(args.iter().cloned()));
    if let Some(path) = parsed.ok().and_then(|cli| cli.config)
        && load_config(Path::new(&path), environment.clone()).is_none()
    {
        return ExitCode::FAILURE;
    }
    let cli_io = CliIo::new(Box::new(io::stdout()), Box::new(io::stderr()));
    let Ok(runtime) = Builder::new_multi_thread().enable_all().build() else {
        tracing::error!("the proxy runtime could not be built");
        return ExitCode::FAILURE;
    };
    runtime.block_on(run_cli(&args, &mut environment, &cli_io, &parts))
}
