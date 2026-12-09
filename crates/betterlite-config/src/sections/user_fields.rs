mod tests;

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{resolve_number, resolve_string};
use crate::sections::Section;
use crate::sections::auth_user_lookup::DefaultUserParams;

pub const MAX_BUDGET_PATH: &str = "litellm_settings.max_internal_user_budget";
pub const DURATION_PATH: &str = "litellm_settings.internal_user_budget_duration";
pub const PROXY_ADMIN_ROLE: &str = "proxy_admin";
pub const INTERNAL_USER_ROLE: &str = "internal_user";
pub const AVAILABLE_TEAMS_KEY: &str = "available_teams";
pub const MODELS_KEY: &str = "models";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    max_internal_user_budget: Option<RawNumber>,
    internal_user_budget_duration: Option<String>,
}

// litellm.max_internal_user_budget is a float after proxy_server.py's float(), so the resolved value is a JSON number
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub max_internal_user_budget: Option<Number>,
    pub internal_user_budget_duration: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            max_internal_user_budget: resolve_number(
                self.litellm_settings.max_internal_user_budget,
                MAX_BUDGET_PATH,
                lookup,
                budget_number,
            )?,
            internal_user_budget_duration: resolved_text(
                self.litellm_settings.internal_user_budget_duration,
                DURATION_PATH,
                lookup,
            )?,
        })
    }
}

impl Settings {
    // _update_internal_new_user_params' two default blocks: configured params for every non-proxy-admin
    // role, then the internal-user globals, with the globals applied after the params.
    pub fn apply_new_user_defaults(
        &self,
        data: &mut BTreeMap<String, JsonData>,
        user_role: Option<&str>,
        defaults: Option<&DefaultUserParams>,
    ) {
        if user_role != Some(PROXY_ADMIN_ROLE) {
            apply_configured_defaults(data, defaults);
        }
        if user_role == Some(INTERNAL_USER_ROLE) {
            self.apply_internal_user_budget(data);
        }
    }

    fn apply_internal_user_budget(&self, data: &mut BTreeMap<String, JsonData>) {
        if let Some(amount) = &self.max_internal_user_budget
            && is_absent_or_null(data.get("max_budget"))
        {
            data.insert("max_budget".to_owned(), JsonData::Number(amount.clone()));
        }
        if let Some(duration) = &self.internal_user_budget_duration
            && is_absent_or_null(data.get("budget_duration"))
        {
            data.insert(
                "budget_duration".to_owned(),
                JsonData::String(duration.clone()),
            );
        }
    }
}

// a truthy default_internal_user_params fills a missing or null key, and only models also fills an empty list
fn apply_configured_defaults(
    data: &mut BTreeMap<String, JsonData>,
    defaults: Option<&DefaultUserParams>,
) {
    let Some(params) = defaults.filter(|params| !params.values.is_empty()) else {
        return;
    };
    for (key, value) in &params.values {
        if key == AVAILABLE_TEAMS_KEY {
            continue;
        }
        let replace = match data.get(key) {
            None | Some(JsonData::Null) => true,
            Some(JsonData::Array(items)) => key == MODELS_KEY && items.is_empty(),
            Some(
                JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_),
            ) => false,
        };
        if replace {
            data.insert(key.clone(), value.clone());
        }
    }
}

fn is_absent_or_null(value: Option<&JsonData>) -> bool {
    match value {
        None | Some(JsonData::Null) => true,
        Some(
            JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => false,
    }
}

// the same JSON number the config wrote, so an integer 0 and a float 0.5 both reach the user row as written
fn budget_number(text: &str, path: &str) -> Result<Number, ConfigError> {
    text.parse::<Number>().map_err(|_source| invalid(path))
}

// an os.environ/ reference with an empty value counts as unset; a written empty string is kept
fn resolved_text<L>(
    value: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(text) = value else {
        return Ok(None);
    };
    let from_environment = text.starts_with("os.environ/");
    let resolved = resolve_string(text, path, lookup)?;
    if from_environment && resolved.is_empty() {
        return Ok(None);
    }
    Ok(Some(resolved))
}

fn invalid(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
