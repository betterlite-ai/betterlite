use std::collections::BTreeMap;

use betterlite_config::api::fine_tuning_provider_config::FINETUNE_SETTINGS;
use betterlite_config::api::provider_settings_list::{
    SettingsList, SettingsListError, provider_settings, set_settings_list,
};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CaseInput {
    env: BTreeMap<String, String>,
    steps: Vec<Step>,
}

// one settings call: a set carries the config, a get names the provider
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    action: Action,
    #[serde(default)]
    config: Option<Json>,
    #[serde(default)]
    provider: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Set,
    Get,
}

// the get_*_provider_config a settings list answers its lookups with
pub(crate) type SettingsLookup =
    fn(Option<&[Json]>, &str) -> Result<Option<Json>, SettingsListError>;

pub(crate) struct Op;

// the class LiteLLM's own failure carries; a non-map entry fails on its .get
fn config_error(error: &SettingsListError) -> Box<HelperError> {
    let class = match error {
        SettingsListError::NotAProviderMap { .. } => "AttributeError",
        SettingsListError::Unset { .. }
        | SettingsListError::NotAList { .. }
        | SettingsListError::Environment(_) => "ValueError",
    };
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: error.to_string(),
    })
}

// the set and get steps of one settings-list case, shared by every list LiteLLM keeps this way
pub(crate) fn run_settings_steps(
    input: &CaseInput,
    list: SettingsList,
    lookup: SettingsLookup,
) -> HelperResult {
    let mut current: Option<Vec<Json>> = None;
    let mut results = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        match step.action {
            Action::Set => {
                current = set_settings_list(current, step.config.as_ref(), list, &input.env)
                    .map_err(|error| config_error(&error))?;
                results.push(Json::Null);
            }
            Action::Get => {
                let Some(provider) = step.provider.as_deref() else {
                    return Err(Box::new(HelperError {
                        class: "ValueError".to_owned(),
                        status: None,
                        error_type: Some(None),
                        param: Some(None),
                        code: Some(None),
                        message: "'provider'".to_owned(),
                    }));
                };
                let found =
                    lookup(current.as_deref(), provider).map_err(|error| config_error(&error))?;
                results.push(found.unwrap_or(Json::Null));
            }
        }
    }
    Ok(json!({ "results": results }))
}

impl Helper for Op {
    type Input = CaseInput;

    fn run(input: &Self::Input) -> HelperResult {
        run_settings_steps(input, FINETUNE_SETTINGS, |current, provider| {
            provider_settings(current, provider, FINETUNE_SETTINGS)
        })
    }
}
