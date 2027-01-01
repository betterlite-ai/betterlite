use betterlite_env::EnvError;
use thiserror::Error;

// RoutingArgs(**routing_strategy_args) validates each usage group's ttl when Router.__init__ builds its selector
#[derive(Debug, Error)]
pub enum UsageTtlError {
    #[error(
        "router_settings.routing_groups.{index}.routing_strategy_args.ttl must be a whole number of seconds, not negative"
    )]
    NotSeconds { index: usize },
    #[error(
        "router_settings.routing_groups.{index}.routing_strategy_args.ttl reads the environment variable {variable}, which is not set"
    )]
    MissingEnvironment { index: usize, variable: String },
    #[error(transparent)]
    Environment(#[from] EnvError),
}
