use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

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
    #[serde(default, rename = "require_auth_for_metrics_endpoint")]
    metrics_required: JsonValue,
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

// A switch LiteLLM reads with `is True`; the wrapper keeps this section inside clippy's two-bool struct limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuthSwitch(pub bool);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub metrics_required: bool,
    pub custom_key_header_name: Option<String>,
    pub enable_jwt_auth: AuthSwitch,
    pub enable_oauth2_auth: AuthSwitch,
    pub enable_oauth2_proxy_auth: AuthSwitch,
    pub pass_through_endpoints: Option<Vec<PassThroughEndpoint>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            metrics_required: true,
            custom_key_header_name: None,
            enable_jwt_auth: AuthSwitch(false),
            enable_oauth2_auth: AuthSwitch(false),
            enable_oauth2_proxy_auth: AuthSwitch(false),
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
    #[serde(
        default,
        skip_serializing_if = "PassThroughAuth::is_missing",
        serialize_with = "serde_with::As::<serde_with::FromInto<JsonValue>>::serialize"
    )]
    pub auth: PassThroughAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_auth_parser: Option<String>,
}

// Three states, because LiteLLM's `endpoint.get("auth", True) is not True` tells an absent key from a null one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "JsonValue")]
pub enum PassThroughAuth {
    #[default]
    Missing,
    Enforced,
    Disabled,
}

impl PassThroughAuth {
    #[must_use]
    pub const fn is_missing(&self) -> bool {
        match self {
            Self::Missing => true,
            Self::Enforced | Self::Disabled => false,
        }
    }
}

impl From<JsonValue> for PassThroughAuth {
    fn from(value: JsonValue) -> Self {
        if value == JsonValue::Bool(true) {
            return Self::Enforced;
        }
        Self::Disabled
    }
}

impl From<PassThroughAuth> for JsonValue {
    fn from(auth: PassThroughAuth) -> Self {
        Self::Bool(!matches!(auth, PassThroughAuth::Disabled))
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
            metrics_required: self.litellm_settings.metrics_required != JsonValue::Bool(false),
            custom_key_header_name: resolve_optional(
                general_settings.litellm_key_header_name,
                CUSTOM_HEADER_PATH,
                lookup,
            )?,
            enable_jwt_auth: AuthSwitch(matches!(
                general_settings.enable_jwt_auth,
                JsonValue::Bool(true)
            )),
            enable_oauth2_auth: AuthSwitch(matches!(
                general_settings.enable_oauth2_auth,
                JsonValue::Bool(true)
            )),
            enable_oauth2_proxy_auth: AuthSwitch(matches!(
                general_settings.enable_oauth2_proxy_auth,
                JsonValue::Bool(true)
            )),
            pass_through_endpoints: endpoints(general_settings.pass_through_endpoints, lookup)?,
        })
    }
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
            auth: if matches!(entry.auth, PassThroughAuth::Missing) {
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
