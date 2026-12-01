use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const METRICS_PATH: &str = "litellm_settings.require_auth_for_metrics_endpoint";
const CUSTOM_HEADER_PATH: &str = "general_settings.litellm_key_header_name";
const PASSTHROUGH_PATH: &str = "general_settings.pass_through_endpoints";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLitellm,
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawLitellm {
    #[serde(default)]
    require_auth_for_metrics_endpoint: JsonValue,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    litellm_key_header_name: Option<String>,
    // LiteLLM reads these three with `is True`, so any other shape keeps the switch off
    #[serde(default)]
    enable_jwt_auth: JsonValue,
    #[serde(default)]
    enable_oauth2_auth: JsonValue,
    #[serde(default)]
    enable_oauth2_proxy_auth: JsonValue,
    pass_through_endpoints: Option<Vec<RawEndpoint>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawEndpoint {
    path: Option<String>,
    #[serde(default)]
    auth: PassThroughAuth,
    headers: Option<BTreeMap<String, String>>,
    custom_auth_parser: Option<String>,
    // the endpoint is LiteLLM's generic pass-through model; these keys belong to the runtime, not this section
    #[serde(flatten)]
    _runtime: BTreeMap<String, JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub require_auth_for_metrics_endpoint: bool,
    pub custom_key_header_name: Option<String>,
    pub enable_jwt_auth: bool,
    pub enable_oauth2_auth: bool,
    pub enable_oauth2_proxy_auth: bool,
    pub pass_through_endpoints: Option<Vec<PassThroughEndpoint>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            require_auth_for_metrics_endpoint: true,
            custom_key_header_name: None,
            enable_jwt_auth: false,
            enable_oauth2_auth: false,
            enable_oauth2_proxy_auth: false,
            pass_through_endpoints: None,
        }
    }
}

// One configured pass-through declaration; a missing `auth` reads as enforced, any value other than true as disabled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassThroughEndpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "PassThroughAuth::is_missing")]
    pub auth: PassThroughAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_auth_parser: Option<String>,
}

// Three states, because LiteLLM's `endpoint.get("auth", True) is not True` tells an absent key from a null one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PassThroughAuth {
    #[default]
    Missing,
    Enforced,
    Disabled,
}

impl PassThroughAuth {
    #[must_use]
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    #[must_use]
    pub const fn is_enforced(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

impl Serialize for PassThroughAuth {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_bool(self.is_enforced())
    }
}

impl<'de> Deserialize<'de> for PassThroughAuth {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = JsonValue::deserialize(deserializer)?;
        Ok(if value == JsonValue::Bool(true) {
            Self::Enforced
        } else {
            Self::Disabled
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
            require_auth_for_metrics_endpoint: self
                .litellm_settings
                .require_auth_for_metrics_endpoint
                != JsonValue::Bool(false),
            custom_key_header_name: resolve_optional(
                general_settings.litellm_key_header_name,
                CUSTOM_HEADER_PATH,
                lookup,
            )?,
            enable_jwt_auth: is_true(general_settings.enable_jwt_auth),
            enable_oauth2_auth: is_true(general_settings.enable_oauth2_auth),
            enable_oauth2_proxy_auth: is_true(general_settings.enable_oauth2_proxy_auth),
            pass_through_endpoints: endpoints(general_settings.pass_through_endpoints, lookup)?,
        })
    }
}

// Python's `is True` is identity, so only the boolean true enables a switch
fn is_true(value: JsonValue) -> bool {
    matches!(value, JsonValue::Bool(true))
}

fn resolve_optional<L>(
    value: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    value
        .map(|text| resolve_string(text, path, lookup))
        .transpose()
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
        let prefix = format!("{PASSTHROUGH_PATH}.{index}");
        endpoints.push(PassThroughEndpoint {
            path: resolve_optional(entry.path, &format!("{prefix}.path"), lookup)?,
            // `is not True` keeps an absent declaration enforced and turns every other value off
            auth: if entry.auth.is_missing() {
                PassThroughAuth::Enforced
            } else {
                entry.auth
            },
            // the credential reads this map's keys; its values are runtime headers and never resolved here
            headers: entry.headers,
            custom_auth_parser: resolve_optional(
                entry.custom_auth_parser,
                &format!("{prefix}.custom_auth_parser"),
                lookup,
            )?,
        });
    }
    Ok(Some(endpoints))
}
