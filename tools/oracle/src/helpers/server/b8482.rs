use betterlite_server_spend::daily_activity_router::registered_paths;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    prefixes: Vec<String>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let listed: Vec<String> = registered_paths()
            .into_iter()
            .filter(|registered| {
                registered.documented
                    && input
                        .prefixes
                        .iter()
                        .any(|prefix| registered.path.starts_with(prefix.as_str()))
            })
            .map(|registered| registered.path)
            .collect();
        Ok(json!(listed))
    }
}
