use betterlite::proxy_cli::deps::run_component;
use betterlite_gateway::cli::Cli;
use betterlite_gateway::routes::GATEWAY_ROUTES;
use clap::Parser as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_component(&cli.config, &cli.host, cli.port, GATEWAY_ROUTES)
}
