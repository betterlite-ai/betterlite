use std::collections::BTreeMap;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const CUSTOM_COMMON_PATH: &str = "general_settings.custom_auth_run_common_checks";
const PASSTHROUGH_PATH: &str = "general_settings.pass_through_endpoints";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    pass_through_endpoints: Option<Vec<RawEndpoint>>,
    custom_auth_run_common_checks: Option<RawFlag>,
}

#[derive(Debug, Default, Deserialize)]
struct RawEndpoint {
    path: Option<String>,
    // LiteLLM keeps every JSON value here and skips the endpoint unless it is the literal true
    #[serde(default)]
    auth: JsonValue,
    #[serde(flatten)]
    _runtime: BTreeMap<String, JsonValue>,
}

// a boolean or the text of an os.environ reference; every other JSON type fails the document
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}

// One configured pass-through declaration, with the literal-true test `endpoint.get("auth") is not True` preserves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassThroughEndpoint {
    pub path: Option<String>,
    pub auth_is_true: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub pass_through_endpoints: Option<Vec<PassThroughEndpoint>>,
    pub custom_auth_run_common_checks: bool,
}

impl Settings {
    // The exemption loop `_run_centralized_common_checks` runs over general_settings.pass_through_endpoints.
    #[must_use]
    pub fn pass_through_skips(&self, route: &str) -> bool {
        let Some(endpoints) = self.pass_through_endpoints.as_ref() else {
            return false;
        };
        endpoints.iter().any(|endpoint| {
            endpoint.path.as_deref().unwrap_or_default() == route && !endpoint.auth_is_true
        })
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general_settings = self.general_settings;
        Ok(Settings {
            pass_through_endpoints: endpoints(general_settings.pass_through_endpoints, lookup)?,
            custom_auth_run_common_checks: flag(
                general_settings.custom_auth_run_common_checks,
                CUSTOM_COMMON_PATH,
                lookup,
            )?,
        })
    }
}

fn endpoints<L>(
    configured: Option<Vec<RawEndpoint>>,
    lookup: &L,
) -> Result<Option<Vec<PassThroughEndpoint>>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(entries) = configured else {
        return Ok(None);
    };
    let mut endpoints = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        endpoints.push(PassThroughEndpoint {
            path: entry
                .path
                .map(|text| {
                    resolve_string(text, &format!("{PASSTHROUGH_PATH}.{index}.path"), lookup)
                })
                .transpose()?,
            // missing, null, false and every non-boolean value leave the endpoint unauthenticated
            auth_is_true: entry.auth == JsonValue::Bool(true),
        });
    }
    Ok(Some(endpoints))
}

// An os.environ reference is read as the flag it names; a literal string is a type error that names the field.
fn flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None | Some(RawFlag::Boolean(false)) => Ok(false),
        Some(RawFlag::Boolean(true)) => Ok(true),
        Some(RawFlag::Text(text)) => {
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
    }
}
