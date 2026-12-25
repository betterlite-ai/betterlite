use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use serde::Deserialize;

mod tests;

const COMMON_CHECKS_PATH: &str = "general_settings.custom_auth_run_common_checks";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    custom_auth: Option<String>,
    custom_auth_run_common_checks: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}

// the dotted module.function a Python loader resolves at startup, kept unresolved so the slot owns that failure
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub callable: Option<String>,
    pub run_common_checks: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            callable: self.general_settings.custom_auth,
            run_common_checks: flag(self.general_settings.custom_auth_run_common_checks, lookup)?,
        })
    }
}

fn flag<L>(value: Option<RawFlag>, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(RawFlag::Boolean(enabled)) => Ok(enabled),
        Some(RawFlag::Text(text)) => environment_flag(text, lookup),
    }
}

fn environment_flag<L>(text: String, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(reference) = text.strip_prefix("os.environ/") else {
        return Err(ConfigError::InvalidScalar {
            path: COMMON_CHECKS_PATH.to_owned(),
            value: false,
        });
    };
    let name = reference.to_owned();
    let resolved = resolve_string(text, COMMON_CHECKS_PATH, lookup)?;
    Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
}
