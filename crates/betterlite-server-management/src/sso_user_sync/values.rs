use betterlite_auth::sso_types::roles::is_valid_litellm_user_role;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sso_user_sync::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Number;

pub const INTERNAL_USER_ROLE: &str = "internal_user";
pub const INTERNAL_USER_VIEWER_ROLE: &str = "internal_user_viewer";

// litellm/proxy/_types.py's SSOUserDefinedValues: the six values the SSO callback carries into user creation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SsoUserDefinedValues {
    #[serde(default)]
    pub models: Vec<JsonData>,
    pub user_id: String,
    #[serde(default)]
    pub user_email: Option<String>,
    #[serde(default)]
    pub user_role: Option<String>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default)]
    pub budget_duration: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SsoValuesError {
    #[error("the {field} value is not text")]
    NotText { field: &'static str },
    #[error("the {field} value is not a number")]
    NotANumber { field: &'static str },
    #[error("the {field} value is not a list of model names")]
    NotModels { field: &'static str },
}

// apply_user_info_values_to_sso_user_defined_values: the SSO role wins when valid, else the DB role, else the viewer fallback.
#[must_use]
pub fn apply_user_info_values(
    user_info: Option<&LiteLLMUserTable>,
    values: Option<SsoUserDefinedValues>,
) -> Option<SsoUserDefinedValues> {
    let mut merged = values?;
    if let Some(user) = user_info {
        merged.user_id.clone_from(&user.user_id);
    }
    if !merged
        .user_role
        .as_deref()
        .is_some_and(is_valid_litellm_user_role)
    {
        match user_info.and_then(|user| user.user_role.as_deref()) {
            Some(role) => merged.user_role = Some(role.to_owned()),
            None => merged.user_role = Some(INTERNAL_USER_VIEWER_ROLE.to_owned()),
        }
    }
    if let Some(user) = user_info
        && !user.models.is_empty()
    {
        merged.models.clone_from(&user.models);
    }
    Some(merged)
}

// insert_sso_user's in-place update of user_defined_values, returned instead of mutating the caller's value.
pub fn insert_values(
    values: &SsoUserDefinedValues,
    settings: &Settings,
) -> Result<SsoUserDefinedValues, SsoValuesError> {
    let mut merged = values.clone();
    if let Some(defaults) = settings
        .default_internal_user_params
        .as_ref()
        .filter(|defaults| !defaults.values.is_empty())
    {
        let preserved = merged
            .user_role
            .as_deref()
            .filter(|role| is_valid_litellm_user_role(role))
            .map(str::to_owned);
        overlay_defaults(&mut merged, defaults)?;
        if let Some(role) = preserved {
            merged.user_role = Some(role);
        }
    }
    if merged.user_role.as_deref() == Some(INTERNAL_USER_ROLE) {
        fill_internal_user_budget(&mut merged, settings)?;
    }
    if merged.user_role.is_none() {
        merged.user_role = Some(INTERNAL_USER_VIEWER_ROLE.to_owned());
    }
    Ok(merged)
}

fn overlay_defaults(
    values: &mut SsoUserDefinedValues,
    defaults: &DefaultUserParams,
) -> Result<(), SsoValuesError> {
    for (key, value) in &defaults.values {
        if matches!(value, JsonData::Null) {
            continue;
        }
        match key.as_str() {
            "models" => {
                values.models = models_value(value, "default_internal_user_params.models")?;
            }
            "user_id" => {
                values.user_id = text_value(value, "default_internal_user_params.user_id")?;
            }
            "user_email" => {
                values.user_email = Some(text_value(
                    value,
                    "default_internal_user_params.user_email",
                )?);
            }
            "user_role" => {
                values.user_role =
                    Some(text_value(value, "default_internal_user_params.user_role")?);
            }
            "max_budget" => {
                values.max_budget = Some(number_value(
                    value,
                    "default_internal_user_params.max_budget",
                )?);
            }
            "budget_duration" => {
                values.budget_duration = Some(text_value(
                    value,
                    "default_internal_user_params.budget_duration",
                )?);
            }
            _ => {}
        }
    }
    Ok(())
}

fn fill_internal_user_budget(
    values: &mut SsoUserDefinedValues,
    settings: &Settings,
) -> Result<(), SsoValuesError> {
    if values.max_budget.is_none()
        && let Some(amount) = settings.max_internal_user_budget.as_ref()
    {
        values.max_budget = Some(number_decimal(amount, "max_internal_user_budget")?);
    }
    if values.budget_duration.is_none() {
        values
            .budget_duration
            .clone_from(&settings.internal_user_budget_duration);
    }
    Ok(())
}

fn text_value(value: &JsonData, field: &'static str) -> Result<String, SsoValuesError> {
    let JsonData::String(text) = value else {
        return Err(SsoValuesError::NotText { field });
    };
    Ok(text.clone())
}

fn models_value(value: &JsonData, field: &'static str) -> Result<Vec<JsonData>, SsoValuesError> {
    let JsonData::Array(items) = value else {
        return Err(SsoValuesError::NotModels { field });
    };
    if !items.iter().all(|item| matches!(item, JsonData::String(_))) {
        return Err(SsoValuesError::NotModels { field });
    }
    Ok(items.clone())
}

fn number_value(value: &JsonData, field: &'static str) -> Result<Decimal, SsoValuesError> {
    let JsonData::Number(number) = value else {
        return Err(SsoValuesError::NotANumber { field });
    };
    number_decimal(number, field)
}

fn number_decimal(number: &Number, field: &'static str) -> Result<Decimal, SsoValuesError> {
    let text = number.to_string();
    text.parse::<Decimal>()
        .or_else(|_error| Decimal::from_scientific(&text))
        .map_err(|_error| SsoValuesError::NotANumber { field })
}
