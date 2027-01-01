#![cfg(test)]

pub(crate) mod config_admin;
mod database_cases;
mod doubles;
mod jobs;
mod lifespan_cases;
mod router_cases;
mod shutdown_cases;
mod spend_stop;
mod startup_cases;
mod startup_runtime_cases;
mod support;

use betterlite_server::state::shared::SharedCli;
use betterlite_server_management::pre_call::rewrites::CliOverrides;
use rstest::rstest;

use self::support::detached_startup;
use crate::lifespan::initialize::{CliGeneralConfig, CliModelConfig};
use crate::lifespan::ports::StartupSteps as _;

#[rstest]
#[case::quick_start(Some("gpt-4o"))]
#[case::config_only(None)]
#[tokio::test]
async fn cli_model_install_is_accepted(#[case] model: Option<&str>) {
    let cli_model = CliModelConfig {
        alias: Some("fast".to_owned()),
        cli: SharedCli {
            user_model: model.map(str::to_owned),
            cli_overrides: CliOverrides {
                temperature: Some(0.2_f64),
                request_timeout: Some(30.0_f64),
                max_tokens: Some(64_i64),
                api_base: Some("http://127.0.0.1:9/v1".to_owned()),
                headers: None,
            },
        },
        general: CliGeneralConfig {
            drop_params: true,
            add_function_to_prompt: true,
            max_budget: None,
        },
    };
    detached_startup()
        .install_cli_model(&cli_model)
        .await
        .unwrap();
}
