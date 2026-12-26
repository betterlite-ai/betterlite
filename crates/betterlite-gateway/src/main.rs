use betterlite::lifespan::ports::ComponentServe;
use betterlite::proxy_cli::deps::{production_parts, run_component};
use betterlite_config::loader::startup::process_environment;
use betterlite_gateway::cli::Cli;
use betterlite_gateway::launch::component_args;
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
    let mut environment = process_environment();
    let component = match component_args(&cli, &mut environment) {
        Ok(component) => component,
        Err(error) => {
            tracing::error!("betterlite gateway: {error}");
            return error.exit_code();
        }
    };
    run_component(&parts, environment, &component)
}
