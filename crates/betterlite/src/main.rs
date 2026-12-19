use betterlite::lifespan::ports::RealProxyServe;
use betterlite::proxy_cli::deps::{CliIo, production_parts};
use betterlite::proxy_cli::run_cli;
use betterlite_config::loader::startup::process_environment;
use betterlite_http::health_probe::{
    HEALTH_TIMEOUT, HealthTransport, ReqwestHealth, TransportError,
};
use std::env;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::runtime::Builder;
use tokio::task::block_in_place;

struct HealthProbe;

impl HealthTransport for HealthProbe {
    fn get(&self, url: &str) -> Result<String, TransportError> {
        // The blocking client must be built, used and dropped outside the async runtime.
        block_in_place(|| ReqwestHealth::new(HEALTH_TIMEOUT)?.get(url))
    }
}

// the proxy and its collector subcommand both run through run_cli with the production lifespan parts
#[cfg_attr(test, mutants::skip)]
fn main() -> ExitCode {
    let mut parts = production_parts(Arc::new(RealProxyServe));
    parts.health = Some(Arc::new(HealthProbe));
    let mut args = Vec::new();
    for argument in env::args_os().skip(1) {
        let Ok(text) = argument.into_string() else {
            tracing::error!("a command line argument is not valid UTF-8");
            return ExitCode::from(2);
        };
        args.push(text);
    }
    let mut environment = process_environment();
    let cli_io = CliIo::new(Box::new(io::stdout()), Box::new(io::stderr()));
    let Ok(runtime) = Builder::new_multi_thread().enable_all().build() else {
        tracing::error!("the proxy runtime could not be built");
        return ExitCode::FAILURE;
    };
    runtime.block_on(run_cli(&args, &mut environment, &cli_io, &parts))
}
