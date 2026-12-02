use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use betterlite_models::decisions::Json;
use serde::Deserialize;
mod tests;
const ALLOW_USER_AUTH_PATH: &str = "general_settings.allow_user_auth";
const CUSTOM_AUTH_PATH: &str = "general_settings.custom_auth";
const POST_CHECKS_PATH: &str = "litellm_settings.enable_post_custom_auth_checks";
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
    #[serde(default)]
    litellm_settings: Library,
}
#[derive(Debug, Default, Deserialize)]
struct General {
    allow_user_auth: Option<RawFlag>,
    custom_auth: Option<Json>,
}
#[derive(Debug, Default, Deserialize)]
struct Library {
    enable_post_custom_auth_checks: Option<RawFlag>,
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}
#[derive(Debug, Clone, Copy, Default)]
pub struct Settings {
    pub allow_user_auth: bool,
    pub post_checks: bool,
}
impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        if self
            .general_settings
            .custom_auth
            .as_ref()
            .is_some_and(|value| *value != Json::Null)
        {
            return Err(ConfigError::Unsupported {
                paths: vec![CUSTOM_AUTH_PATH.to_owned()],
            });
        }
        Ok(Settings {
            allow_user_auth: flag(
                self.general_settings.allow_user_auth,
                ALLOW_USER_AUTH_PATH,
                lookup,
            )?,
            post_checks: flag(
                self.litellm_settings.enable_post_custom_auth_checks,
                POST_CHECKS_PATH,
                lookup,
            )?,
        })
    }
}
fn flag<L: EnvironmentLookup>(
    value: Option<RawFlag>,
    path: &str,
    lookup: &L,
) -> Result<bool, ConfigError> {
    match value {
        None => Ok(false),
        Some(RawFlag::Boolean(enabled)) => Ok(enabled),
        Some(RawFlag::Text(text)) => environment_flag(text, path, lookup),
    }
}
fn environment_flag<L: EnvironmentLookup>(
    text: String,
    path: &str,
    lookup: &L,
) -> Result<bool, ConfigError> {
    let Some(reference) = text.strip_prefix("os.environ/") else {
        return Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        });
    };
    let name = reference.to_owned();
    let resolved = resolve_string(text, path, lookup)?;
    Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
}
