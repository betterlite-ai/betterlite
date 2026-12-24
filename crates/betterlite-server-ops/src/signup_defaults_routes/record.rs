use super::decode::{SignupDefaults, SignupKind};
use super::error::SignupError;
use crate::settings_services::keys::SettingKey;
use crate::settings_services::records::SettingsRecord;
use crate::settings_services::schema::{RootSchema, root_schema};
use betterlite_config::sections::settings::JsonValue;
use std::collections::BTreeMap;

pub struct Record {
    schema: RootSchema,
    values: BTreeMap<String, JsonValue>,
}

impl SettingsRecord for Record {
    fn schema(&self) -> &RootSchema {
        &self.schema
    }
    fn values(&self) -> BTreeMap<String, JsonValue> {
        self.values.clone()
    }
    fn field_default(&self, field_name: &str) -> Option<JsonValue> {
        self.schema
            .properties
            .get(field_name)
            .and_then(|field| field.passthrough.get("default"))
            .cloned()
    }
}

pub fn record(defaults: &SignupDefaults) -> Result<Record, SignupError> {
    let schema = match defaults {
        SignupDefaults::User(_) => include_str!("fixtures/user.json"),
        SignupDefaults::Team(_) => include_str!("fixtures/team.json"),
    };
    Ok(Record {
        schema: root_schema(&serde_json::from_str(schema)?)?,
        values: serde_json::from_slice(&serde_json::to_vec(defaults)?)?,
    })
}

impl SignupKind {
    #[must_use]
    pub const fn setting(self) -> SettingKey {
        match self {
            Self::User => SettingKey::DefaultInternalUserParams,
            Self::Team => SettingKey::DefaultTeamParams,
        }
    }
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::User => "Internal user settings updated successfully",
            Self::Team => "Default team settings updated successfully",
        }
    }
}
