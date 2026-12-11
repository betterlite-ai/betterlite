mod tests;

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::user_fields;

pub const INTERNAL_USER_ROLE: &str = user_fields::INTERNAL_USER_ROLE;

// _update_internal_user_params reads the same litellm_settings globals /user/new reads, through the same parser.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(user_fields::Raw);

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
        let parsed: user_fields::Settings = Section::convert(self.0, lookup)?;
        Ok(Settings {
            max_internal_user_budget: parsed.max_internal_user_budget,
            internal_user_budget_duration: parsed.internal_user_budget_duration,
        })
    }
}

impl Settings {
    // The explicit role fills only omitted budget keys, and the default duration skips the explicit-field validator.
    pub fn apply_update_defaults<E, F>(
        &self,
        values: &mut BTreeMap<String, JsonData>,
        user_role: Option<&str>,
        budget_reset_at: F,
    ) -> Result<(), E>
    where
        F: FnOnce(&str) -> Result<JsonData, E>,
    {
        if user_role != Some(INTERNAL_USER_ROLE) {
            return Ok(());
        }
        if let Some(amount) = &self.max_internal_user_budget
            && !values.contains_key("max_budget")
        {
            values.insert("max_budget".to_owned(), JsonData::Number(amount.clone()));
        }
        if let Some(duration) = &self.internal_user_budget_duration
            && !values.contains_key("budget_duration")
        {
            values.insert(
                "budget_duration".to_owned(),
                JsonData::String(duration.clone()),
            );
            values.insert("budget_reset_at".to_owned(), budget_reset_at(duration)?);
        }
        Ok(())
    }
}
