mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

const PUBLIC_GROUPS_PATH: &str = "litellm_settings.public_model_groups";

// The two settings the model group routes read: litellm.public_model_groups and general_settings.infer_model_from_keys.
#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLitellm,
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, serde::Deserialize)]
struct RawLitellm {
    public_model_groups: Option<JsonValue>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct RawGeneral {
    infer_model_from_keys: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub public_model_groups: Option<Vec<String>>,
    pub infer_model_from_keys: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            public_model_groups: public_model_groups(
                self.litellm_settings.public_model_groups.as_ref(),
            )?,
            infer_model_from_keys: self.general_settings.infer_model_from_keys.unwrap_or(false),
        })
    }
}

// litellm_settings.public_model_groups is Optional[List[str]]: absent and null are unset, and a listed member is a string.
pub fn public_model_groups(
    configured: Option<&JsonValue>,
) -> Result<Option<Vec<String>>, ConfigError> {
    let Some(value) = configured else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let JsonValue::Array(items) = value else {
        return Err(invalid_scalar(value));
    };
    let mut groups = Vec::with_capacity(items.len());
    for item in items {
        let JsonValue::String(name) = item else {
            return Err(invalid_scalar(item));
        };
        groups.push(name.clone());
    }
    Ok(Some(groups))
}

fn invalid_scalar(value: &JsonValue) -> ConfigError {
    ConfigError::InvalidScalar {
        path: PUBLIC_GROUPS_PATH.to_owned(),
        value: matches!(value, JsonValue::Bool(true)),
    }
}
