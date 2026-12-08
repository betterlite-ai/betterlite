use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

#[path = "request_setup/tests.rs"]
mod tests;

const FORWARDED_FOR_PATH: &str = "general_settings.use_x_forwarded_for";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    use_x_forwarded_for: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
    Other(IgnoredAny),
}

// absent and null both leave the forwarded-for choice unconfigured, which the request stage reads as "no override"
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub use_x_forwarded_for: Option<bool>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            use_x_forwarded_for: flag(
                self.general_settings.use_x_forwarded_for,
                FORWARDED_FOR_PATH,
                lookup,
            )?,
        })
    }
}

// a bool flag accepts a YAML bool or one os.environ reference, and an empty variable counts as unset
fn flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(None),
        Some(RawFlag::Boolean(enabled)) => Ok(Some(enabled)),
        Some(RawFlag::Text(reference)) => environment_flag(reference, path, lookup),
        Some(RawFlag::Other(_)) => Err(ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        }),
    }
}

fn environment_flag<L>(
    reference: String,
    path: &str,
    lookup: &L,
) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(variable) = reference.strip_prefix("os.environ/").map(str::to_owned) else {
        return Err(ConfigError::Environment {
            source: betterlite_env::EnvError::Bool {
                name: path.to_owned(),
            },
        });
    };
    let resolved = resolve_string(reference, path, lookup)?;
    Ok(betterlite_env::flag(&variable, &resolved)?)
}
