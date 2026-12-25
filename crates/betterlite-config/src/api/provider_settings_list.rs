use betterlite_models::decisions::Json;
use thiserror::Error;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;

// a top-level provider settings list such as finetune_settings or files_settings, by the names LiteLLM's errors give it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsList {
    pub key: &'static str,
    pub global: &'static str,
    pub kind: &'static str,
}

#[derive(Debug, Error)]
pub enum SettingsListError {
    #[error("{global} is not set, set it on your config.yaml file.")]
    Unset { global: &'static str },
    #[error("invalid {kind} config, expected a list is not a list")]
    NotAList { kind: &'static str },
    // Python reaches a non-dict entry with .get, so the lookup fails instead of skipping it
    #[error("'{kind}' object has no attribute 'get'")]
    NotAProviderMap { kind: &'static str },
    #[error(transparent)]
    Environment(#[from] ConfigError),
}

impl SettingsListError {
    // the loader reports the key's path, and its bool flag only when the value written was a true
    pub(crate) fn into_config(self, list: SettingsList, raw: Option<&Json>) -> ConfigError {
        match self {
            Self::Environment(error) => error,
            Self::Unset { .. } | Self::NotAList { .. } | Self::NotAProviderMap { .. } => {
                ConfigError::InvalidScalar {
                    path: list.key.to_owned(),
                    value: matches!(raw, Some(Json::Bool(true))),
                }
            }
        }
    }
}

// set_fine_tuning_config and set_files_config: None keeps the current list, a list stores its shallow os.environ/ strings resolved
pub fn set_settings_list<L>(
    current: Option<Vec<Json>>,
    config: Option<&Json>,
    list: SettingsList,
    lookup: &L,
) -> Result<Option<Vec<Json>>, SettingsListError>
where
    L: EnvironmentLookup,
{
    let items = match config {
        None | Some(Json::Null) => return Ok(current),
        Some(Json::List(items)) => items,
        Some(_) => return Err(SettingsListError::NotAList { kind: list.kind }),
    };
    let mut settings = Vec::with_capacity(items.len());
    for item in items {
        settings.push(resolve_setting(item, list, lookup)?);
    }
    Ok(Some(settings))
}

// one entry: a map has its shallow os.environ/ strings resolved, anything else is kept
fn resolve_setting<L>(item: &Json, list: SettingsList, lookup: &L) -> Result<Json, ConfigError>
where
    L: EnvironmentLookup,
{
    let Json::Object(entries) = item else {
        return Ok(item.clone());
    };
    let mut resolved = entries.clone();
    for value in resolved.values_mut() {
        let Json::Text(text) = value else {
            continue;
        };
        if text.starts_with("os.environ/") {
            *value = Json::Text(resolve_string(text.clone(), list.key, lookup)?);
        }
    }
    Ok(Json::Object(resolved))
}

// the get_*_provider_config lookup: the whole first entry whose custom_llm_provider matches
pub fn provider_settings(
    current: Option<&[Json]>,
    provider: &str,
    list: SettingsList,
) -> Result<Option<Json>, SettingsListError> {
    let Some(settings) = current else {
        return Err(SettingsListError::Unset {
            global: list.global,
        });
    };
    for setting in settings {
        let Json::Object(entries) = setting else {
            return Err(SettingsListError::NotAProviderMap {
                kind: value_kind(setting),
            });
        };
        let matched = entries
            .get("custom_llm_provider")
            .is_some_and(|value| matches!(value, Json::Text(text) if text == provider));
        if matched {
            return Ok(Some(setting.clone()));
        }
    }
    Ok(None)
}

// the type name Python puts in the AttributeError message
fn value_kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "NoneType",
        Json::Bool(_) => "bool",
        Json::Number(number) if number.is_f64() => "float",
        Json::Number(_) => "int",
        Json::Text(_) => "str",
        Json::List(_) => "list",
        Json::Object(_) => "dict",
    }
}
