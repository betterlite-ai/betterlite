use std::collections::BTreeMap;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::sections::settings::JsonValue;

mod tests;

pub const UI_THEME_SETTING: &str = "ui_theme_config";
pub const LOGO_URL: &str = "logo_url";
pub const LOGO_URL_DARK: &str = "logo_url_dark";
pub const FAVICON_URL: &str = "favicon_url";
pub const UI_LOGO_PATH: &str = "UI_LOGO_PATH";
pub const UI_LOGO_PATH_DARK: &str = "UI_LOGO_PATH_DARK";
pub const LITELLM_FAVICON_URL: &str = "LITELLM_FAVICON_URL";

// _UI_THEME_FIELD_ENV_VARS: the env var the branding path reads each stored field from
pub const FIELD_ENV_VARS: [(&str, &str); 3] = [
    (LOGO_URL, UI_LOGO_PATH),
    (LOGO_URL_DARK, UI_LOGO_PATH_DARK),
    (FAVICON_URL, LITELLM_FAVICON_URL),
];

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UIThemeConfig {
    pub logo_url: Option<String>,
    pub logo_url_dark: Option<String>,
    pub favicon_url: Option<String>,
}

impl UIThemeConfig {
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        match name {
            LOGO_URL => self.logo_url.as_deref(),
            LOGO_URL_DARK => self.logo_url_dark.as_deref(),
            FAVICON_URL => self.favicon_url.as_deref(),
            _ => None,
        }
    }

    // model_dump(): every declared field, absent ones as null
    #[must_use]
    pub fn values(&self) -> BTreeMap<String, JsonValue> {
        FIELD_ENV_VARS
            .iter()
            .map(|(field, _env)| ((*field).to_owned(), self.json_field(field)))
            .collect()
    }

    // model_dump(exclude_none=True): only the supplied fields reach the saved block
    #[must_use]
    pub fn set_values(&self) -> BTreeMap<String, JsonValue> {
        FIELD_ENV_VARS
            .iter()
            .filter_map(|(field, _env)| {
                self.field(field)
                    .map(|text| ((*field).to_owned(), JsonValue::String(text.to_owned())))
            })
            .collect()
    }

    fn json_field(&self, name: &str) -> JsonValue {
        self.field(name)
            .map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UIThemeEnvironment {
    pub logo_url: Option<String>,
    pub logo_url_dark: Option<String>,
    pub favicon_url: Option<String>,
}

impl UIThemeEnvironment {
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        match name {
            LOGO_URL => self.logo_url.as_deref(),
            LOGO_URL_DARK => self.logo_url_dark.as_deref(),
            FAVICON_URL => self.favicon_url.as_deref(),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiThemeSettings {
    pub stored: UIThemeConfig,
    pub environment: UIThemeEnvironment,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Raw {
    litellm_settings: Option<LitellmSettings>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LitellmSettings {
    ui_theme_config: Option<UIThemeConfig>,
}

// load_ui_theme_settings reads the three stored fields and the three env names the branding path reads beside them
pub fn load_ui_theme_settings<L>(
    source: &str,
    environment: &L,
) -> Result<UiThemeSettings, ConfigError>
where
    L: EnvironmentLookup + ?Sized,
{
    let (raw, _ignored) = parse_view::<Raw>(source)?;
    let stored = raw
        .litellm_settings
        .and_then(|settings| settings.ui_theme_config)
        .unwrap_or_default();
    Ok(UiThemeSettings {
        stored,
        environment: UIThemeEnvironment {
            logo_url: environment_value(environment, UI_LOGO_PATH),
            logo_url_dark: environment_value(environment, UI_LOGO_PATH_DARK),
            favicon_url: environment_value(environment, LITELLM_FAVICON_URL),
        },
    })
}

// an env string counts as unset when it is empty, like a config reader's empty value
fn environment_value<L>(environment: &L, name: &str) -> Option<String>
where
    L: EnvironmentLookup + ?Sized,
{
    environment.lookup(name).filter(|value| !value.is_empty())
}
