use betterlite::provider_selection::PROVIDERS;
use betterlite::setup_wizard::config::{Environment, build_config};
use betterlite_oracle_helper_api::error::OrHelperError as _;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use secrecy::SecretString;
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
#[error("unknown provider {0}")]
struct UnknownProvider(String);

pub(crate) struct Op;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    providers: Vec<String>,
    env_vars: Environment,
    master_key: SecretString,
}
impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let providers = input
            .providers
            .iter()
            .map(|name| {
                PROVIDERS
                    .iter()
                    .find(|provider| provider.id.as_str() == name)
                    .ok_or_else(|| UnknownProvider(name.clone()))
            })
            .collect::<Result<Vec<_>, _>>()
            .or_config_error()?;
        serde_json::to_value(build_config(&providers, &input.env_vars, &input.master_key))
            .or_config_error()
    }
}
