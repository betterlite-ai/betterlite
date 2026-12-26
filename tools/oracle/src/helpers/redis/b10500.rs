use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    EnvironmentNames,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::EnvironmentNames => {
                let mut names: Vec<String> = ENVIRONMENT_KWARGS
                    .iter()
                    .map(|kwarg| format!("REDIS_{}", kwarg.to_uppercase()))
                    .collect();
                names.sort();
                Ok(json!({ "names": names }))
            }
        }
    }
}
