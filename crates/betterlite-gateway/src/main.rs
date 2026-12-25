use betterlite::lifespan::ports::ComponentServe;
use betterlite::proxy_cli::deps::{ComponentArgs, production_parts, run_component};
use betterlite_config::loader::startup::process_environment;
use betterlite_gateway::cli::Cli;
use betterlite_gateway::launch::{check_pooler, resolve};
use betterlite_gateway::routes::GATEWAY_ROUTES;
use clap::Parser as _;
use std::process::ExitCode;
use std::sync::Arc;

// launch.py's order: the pooler refusal and the launch flags come after logging starts and before the config loads
fn main() -> ExitCode {
    let cli = Cli::parse();
    let parts = production_parts(Arc::new(ComponentServe {
        routes: GATEWAY_ROUTES,
    }));
    let environment = process_environment();
    let settings =
        match check_pooler(&environment).and_then(|()| resolve(&cli.launch, &environment)) {
            Ok(settings) => settings,
            Err(error) => {
                tracing::error!("betterlite gateway: {error}");
                return error.exit_code();
            }
        };
    if settings.workers > 1_i64 {
        tracing::warn!(
            workers = settings.workers,
            "betterlite-gateway serves every request from one process, so the workers setting has no effect"
        );
    }
    let component = ComponentArgs {
        config: &cli.config,
        host: &cli.host,
        port: cli.port,
        // the resolved value, uvicorn's default 5 included, so the proxy CLI never falls back to KEEPALIVE_TIMEOUT on its own
        keepalive_timeout: Some(settings.keep_alive_seconds),
    };
    run_component(&parts, environment, &component)
}
