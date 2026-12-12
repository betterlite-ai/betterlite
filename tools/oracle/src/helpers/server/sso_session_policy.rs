use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sso_browser_session::Policy;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::sso_browser_session::policy::{
    ProviderResult, extract, verify_group,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Input {
    mapping: bool,
    identity: OpenIdIdentity,
    general_settings: General,
    environment: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
struct General {
    ui_access_mode: Option<Mode>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Mode {
    Name(String),
    Group(BTreeMap<String, String>),
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let loader = ConfigLoader {
            lookup: input.environment.clone(),
        };
        let settings = BTreeMap::from([("general_settings", &input.general_settings)]);
        let source = serde_json::to_string(&settings).or_value_error()?;
        let config = loader.load(&source).or_config_error()?;
        let policy = Policy::load(&config, &loader.lookup).or_config_error()?;
        let mapping;
        let result = if input.mapping {
            mapping =
                serde_json::from_value(serde_json::to_value(&input.identity).or_value_error()?)
                    .or_value_error()?;
            ProviderResult::Mapping(&mapping)
        } else {
            ProviderResult::Custom(&input.identity)
        };
        let checked = extract(result, &policy, None).and_then(|parsed| {
            verify_group(result, &policy.access)?;
            Ok(parsed)
        });
        match checked {
            Ok(parsed) => serde_json::to_value(parsed).or_value_error(),
            Err(denial) => {
                serde_json::to_value(denial.code.parse::<u16>().or_value_error()?).or_value_error()
            }
        }
    }
}
