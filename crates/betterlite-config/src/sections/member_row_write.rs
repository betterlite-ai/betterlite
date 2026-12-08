#[path = "member_row_write/tests.rs"]
mod tests;

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_money, resolve_number, resolve_string};
use crate::sections::Section;
use crate::sections::auth_user_lookup::DefaultUserParams;

pub const PARAMS_PATH: &str = "litellm_settings.default_internal_user_params";
pub const MAX_BUDGET_PATH: &str = "litellm_settings.max_internal_user_budget";
pub const DURATION_PATH: &str = "litellm_settings.internal_user_budget_duration";
pub const INTERNAL_USER_ROLE: &str = "internal_user";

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

// litellm.max_internal_user_budget and litellm.internal_user_budget_duration: the missing-key defaults
// get_new_internal_user_defaults reads out of litellm.default_internal_user_params, kept apart here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub max_internal_user_budget: Option<Decimal>,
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
                parse_money,
            )?,
            internal_user_budget_duration: optional_text(
                self.litellm_settings.internal_user_budget_duration,
                DURATION_PATH,
                lookup,
            )?,
        })
    }
}

// get_new_internal_user_defaults' return value: the non-None fields become the new user row's create data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalUserDefaults {
    pub user_id: String,
    pub user_email: Option<String>,
    pub models: Vec<String>,
    pub max_budget: Option<Decimal>,
    pub budget_duration: Option<String>,
}

impl Settings {
    pub fn internal_user_defaults(
        &self,
        params: Option<&DefaultUserParams>,
        user_id: &str,
        supplied_email: Option<&str>,
    ) -> Result<InternalUserDefaults, ConfigError> {
        let values = params.map(|params| &params.values);
        let models = models_value(values.and_then(|values| values.get("models")))?;
        let max_budget = budget_value(self, values.and_then(|values| values.get("max_budget")))?;
        let budget_duration = duration_value(
            self,
            values.and_then(|values| values.get("budget_duration")),
        )?;
        // `user_email or user_info.get(...)`: a truthy supplied email short-circuits the configured one
        let user_email = match supplied_email {
            Some(email) if !email.is_empty() => Some(email.to_owned()),
            _ => email_value(values.and_then(|values| values.get("user_email")))?,
        };
        Ok(InternalUserDefaults {
            user_id: user_id.to_owned(),
            user_email,
            models,
            max_budget,
            budget_duration,
        })
    }
}

impl InternalUserDefaults {
    // the dict get_new_internal_user_defaults returns, with every None field dropped and the fixed role added
    pub fn to_json(&self) -> Result<JsonData, ConfigError> {
        Ok(JsonData::Object(self.fields()?))
    }

    // the same dict as create data: user table column names mapped to their JSON values
    pub fn fields(&self) -> Result<BTreeMap<String, JsonData>, ConfigError> {
        let mut fields = BTreeMap::new();
        fields.insert("user_id".to_owned(), JsonData::String(self.user_id.clone()));
        fields.insert(
            "models".to_owned(),
            JsonData::Array(models_json(&self.models)),
        );
        if let Some(amount) = self.max_budget {
            let number = amount
                .to_f64()
                .and_then(Number::from_f64)
                .ok_or_else(|| invalid(&format!("{PARAMS_PATH}.max_budget")))?;
            fields.insert("max_budget".to_owned(), JsonData::Number(number));
        }
        if let Some(duration) = &self.budget_duration {
            fields.insert(
                "budget_duration".to_owned(),
                JsonData::String(duration.clone()),
            );
        }
        if let Some(email) = &self.user_email {
            fields.insert("user_email".to_owned(), JsonData::String(email.clone()));
        }
        fields.insert(
            "user_role".to_owned(),
            JsonData::String(INTERNAL_USER_ROLE.to_owned()),
        );
        Ok(fields)
    }
}

fn models_json(models: &[String]) -> Vec<JsonData> {
    models
        .iter()
        .map(|model| JsonData::String(model.clone()))
        .collect()
}

// models reads as `user_info.get("models") or []`: every falsey value is the empty list.
fn models_value(value: Option<&JsonData>) -> Result<Vec<String>, ConfigError> {
    let path = format!("{PARAMS_PATH}.models");
    match value {
        None | Some(JsonData::Null) | Some(JsonData::Bool(false)) => Ok(Vec::new()),
        Some(JsonData::Number(number)) if number.as_f64() == Some(0.0_f64) => Ok(Vec::new()),
        Some(JsonData::String(text)) if text.is_empty() => Ok(Vec::new()),
        Some(JsonData::Array(items)) => models_entries(items, &path),
        Some(
            JsonData::Bool(true) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_),
        ) => Err(invalid(&path)),
    }
}

fn models_entries(items: &[JsonData], path: &str) -> Result<Vec<String>, ConfigError> {
    let mut models = Vec::with_capacity(items.len());
    for item in items {
        let JsonData::String(model) = item else {
            return Err(invalid(path));
        };
        models.push(model.clone());
    }
    Ok(models)
}

// a key that is absent takes the global default; a key written as null suppresses it.
fn budget_value(
    settings: &Settings,
    value: Option<&JsonData>,
) -> Result<Option<Decimal>, ConfigError> {
    let Some(value) = value else {
        return Ok(settings.max_internal_user_budget);
    };
    match value {
        JsonData::Null => Ok(None),
        JsonData::Number(number) => number_decimal(number)
            .map(Some)
            .ok_or_else(|| invalid(&format!("{PARAMS_PATH}.max_budget"))),
        JsonData::String(text) => text_decimal(text)
            .map(Some)
            .ok_or_else(|| invalid(&format!("{PARAMS_PATH}.max_budget"))),
        JsonData::Bool(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(invalid(&format!("{PARAMS_PATH}.max_budget")))
        }
    }
}

fn duration_value(
    settings: &Settings,
    value: Option<&JsonData>,
) -> Result<Option<String>, ConfigError> {
    let Some(value) = value else {
        return Ok(settings.internal_user_budget_duration.clone());
    };
    match value {
        JsonData::Null => Ok(None),
        JsonData::String(text) => Ok(Some(text.clone())),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(invalid(&format!("{PARAMS_PATH}.budget_duration")))
        }
    }
}

fn email_value(value: Option<&JsonData>) -> Result<Option<String>, ConfigError> {
    match value {
        None | Some(JsonData::Null) => Ok(None),
        Some(JsonData::String(text)) => Ok(Some(text.clone())),
        Some(
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_),
        ) => Err(invalid(&format!("{PARAMS_PATH}.user_email"))),
    }
}

fn number_decimal(number: &Number) -> Option<Decimal> {
    text_decimal(&number.to_string())
}

fn text_decimal(text: &str) -> Option<Decimal> {
    text.parse::<Decimal>()
        .ok()
        .or_else(|| Decimal::from_scientific(text).ok())
}

// an os.environ/ reference with an empty value counts as unset; a written value is kept as given
fn optional_text<L>(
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
