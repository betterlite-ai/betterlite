use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_ops::app_setup::cors::cors_config;
use serde::{Deserialize, Serialize};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    origins_env: Option<String>,
    credentials_env: Option<String>,
}

#[derive(Debug, Serialize)]
struct Output {
    origins: Vec<String>,
    allow_credentials: bool,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let config = cors_config(
            input.origins_env.as_deref(),
            input.credentials_env.as_deref(),
        );
        Ok(serde_json::to_value(Output {
            origins: config.origins,
            allow_credentials: config.allow_credentials,
        })?)
    }
}
