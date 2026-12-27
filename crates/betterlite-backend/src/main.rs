use betterlite::lifespan::ports::ComponentServe;
use betterlite::proxy_cli::deps::{ComponentArgs, production_parts, run_component};
use betterlite_backend::BACKEND_ROUTES;
use betterlite_backend::cli::Cli;
use betterlite_config::loader::startup::process_environment;
use clap::Parser as _;
use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let parts = production_parts(Arc::new(ComponentServe {
        routes: BACKEND_ROUTES,
    }));
    let component = ComponentArgs {
        config: &cli.config,
        host: &cli.host,
        port: cli.port,
        keepalive_timeout: None,
    };
    run_component(&parts, process_environment(), &component)
}
