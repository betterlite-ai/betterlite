#[path = "team_create/tests.rs"]
mod tests;

use std::fmt::Display;

use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::Error as DeserializeError;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_money, resolve_number, resolve_string};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

pub const SETTINGS_PATH: &str = "litellm_settings.default_team_settings";

// litellm.default_team_settings: the legacy per-team list; new_team reads max_budget from its first entry
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamDefaultSettings {
    pub team_id: String,
    pub max_budget: Option<Decimal>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub default_team_settings: Vec<TeamDefaultSettings>,
}

impl Settings {
    // the legacy fallback uses only the first entry, and only when it names a max_budget
    #[must_use]
    pub fn legacy_max_budget(&self) -> Option<Decimal> {
        self.default_team_settings
            .first()
            .and_then(|entry| entry.max_budget)
    }
}

// default_team_params beats the legacy list, and the request beats both
#[must_use]
pub fn effective_max_budget(
    params: Option<&crate::sections::team_limits::DefaultTeamParams>,
    legacy: &Settings,
) -> Option<Decimal> {
    params
        .and_then(|settings| settings.max_budget)
        .or_else(|| legacy.legacy_max_budget())
}

// budget_duration is the one default an explicit null suppresses: it asks for a never-resetting budget
#[must_use]
pub fn applies_default(field: &str, was_set: bool) -> bool {
    field != "budget_duration" || !was_set
}

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    default_team_settings: Option<JsonValue>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            default_team_settings: match self.litellm_settings.default_team_settings {
                None | Some(JsonValue::Null) => Vec::new(),
                Some(value) => team_settings(&value, lookup)?,
            },
        })
    }
}

fn team_settings<L>(value: &JsonValue, lookup: &L) -> Result<Vec<TeamDefaultSettings>, ConfigError>
where
    L: EnvironmentLookup,
{
    let JsonValue::Array(entries) = value else {
        return Err(yaml_error(SETTINGS_PATH, "the value must be a list"));
    };
    let mut settings = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        settings.push(team_setting(entry, index, lookup)?);
    }
    Ok(settings)
}

fn team_setting<L>(
    entry: &JsonValue,
    index: usize,
    lookup: &L,
) -> Result<TeamDefaultSettings, ConfigError>
where
    L: EnvironmentLookup,
{
    let JsonValue::Object(fields) = entry else {
        return Err(invalid_entry(index, python_type(entry)));
    };
    let Some(JsonValue::String(team_id)) = fields.get("team_id") else {
        return Err(invalid_entry(index, format!("dict_keys([{}])", keys(fields))));
    };
    let path = format!("{SETTINGS_PATH}[{index}]");
    let team_id = resolve_string(team_id.clone(), &format!("{path}.team_id"), lookup)?;
    let max_budget = match fields.get("max_budget") {
        None | Some(JsonValue::Null) => None,
        Some(amount) => {
            let raw: RawNumber = serde_json::from_value(amount.clone())
                .map_err(|_error| yaml_error(&format!("{path}.max_budget"), "the value must be a number"))?;
            resolve_number(Some(raw), &format!("{path}.max_budget"), lookup, parse_money)?
        }
    };
    Ok(TeamDefaultSettings { team_id, max_budget })
}

// LiteLLM reports every rejected entry as a missing team_id, dict or not
fn invalid_entry<M>(index: usize, passed: M) -> ConfigError
where
    M: Display,
{
    yaml_error(
        SETTINGS_PATH,
        format!(
            "team_id missing from default_team_settings at index={index}\npassed in value={passed}"
        ),
    )
}

fn keys(fields: &serde_json::Map<String, JsonValue>) -> String {
    fields
        .keys()
        .map(|name| format!("'{}'", name.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect::<Vec<String>>()
        .join(", ")
}

fn python_type(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "<class 'NoneType'>",
        JsonValue::Bool(_) => "<class 'bool'>",
        JsonValue::Number(number) => {
            if number.is_f64() {
                "<class 'float'>"
            } else {
                "<class 'int'>"
            }
        }
        JsonValue::String(_) => "<class 'str'>",
        JsonValue::Array(_) => "<class 'list'>",
        JsonValue::Object(_) => "<class 'dict'>",
    }
}

fn yaml_error<M>(path: &str, message: M) -> ConfigError
where
    M: Display,
{
    ConfigError::Yaml {
        source: <serde_saphyr::Error as DeserializeError>::custom(format!("{path}: {message}")),
    }
}
