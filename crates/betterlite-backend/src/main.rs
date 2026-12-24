use betterlite::proxy_cli::deps::run_component;
use betterlite_backend::BACKEND_ROUTES;
use betterlite_backend::cli::Cli;
use clap::Parser as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_component(&cli.config, &cli.host, cli.port, BACKEND_ROUTES)
}
