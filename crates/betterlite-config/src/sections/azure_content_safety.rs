use std::collections::BTreeMap;

use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::legacy_guardrails::RawSpec;

#[path = "azure_content_safety/tests.rs"]
mod tests;

const CALLBACK: &str = "azure_content_safety";
const PARAMS_PATH: &str = "litellm_settings.azure_content_safety_params";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    #[serde(default)]
    callbacks: Option<RawCallbacks>,
    #[serde(default)]
    azure_content_safety_params: Option<RawParams>,
    #[serde(default)]
    guardrails: Vec<IndexMap<String, RawSpec>>,
}

// only a list can name the callback; callback_settings refuses any other value
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawCallbacks {
    Names(Vec<RawCallback>),
    Other(IgnoredAny),
}

// LiteLLM compares each entry with isinstance(callback, str), so an entry of another type names nothing
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawCallback {
    Name(String),
    Other(IgnoredAny),
}

// the params are read only when the callback is listed, so any shape loads until then
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawParams {
    Mapping(IndexMap<String, Option<RawParam>>),
    Other(IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawParam {
    Text(String),
    Thresholds(BTreeMap<String, i64>),
    Other(IgnoredAny),
}

// _PROXY_AzureContentSafety(endpoint, api_key, thresholds=None), the constructor the params are spread into
#[derive(Debug, Clone)]
pub struct AzureContentSafetyParams {
    pub endpoint: String,
    pub api_key: SecretString,
    pub thresholds: Option<BTreeMap<String, i64>>,
}

#[derive(Debug, Clone, Default)]
pub struct AzureContentSafetySettings {
    pub params: Option<AzureContentSafetyParams>,
}

pub type Settings = AzureContentSafetySettings;

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let settings = self.litellm_settings;
        let listed = match &settings.callbacks {
            Some(RawCallbacks::Names(callbacks)) => callbacks
                .iter()
                .any(|callback| matches!(callback, RawCallback::Name(name) if name == CALLBACK)),
            Some(RawCallbacks::Other(_)) | None => false,
        };
        // init_guardrails hands a default_on item's callbacks to the same arm, which reads the same params
        let legacy = settings
            .guardrails
            .iter()
            .flat_map(IndexMap::values)
            .any(|spec| spec.default_on && spec.callbacks.iter().any(|name| name == CALLBACK));
        if !listed && !legacy {
            return Ok(Settings::default());
        }
        let params = constructor_params(settings.azure_content_safety_params)?;
        Ok(Settings {
            params: Some(params),
        })
    }
}

// LiteLLM spreads litellm_settings["azure_content_safety_params"] into the constructor, so a bad mapping or key stops startup
fn constructor_params(raw: Option<RawParams>) -> Result<AzureContentSafetyParams, ConfigError> {
    let Some(RawParams::Mapping(mut fields)) = raw else {
        return Err(ConfigError::InvalidScalar {
            path: PARAMS_PATH.to_owned(),
            value: false,
        });
    };
    let endpoint = fields.shift_remove("endpoint").flatten();
    let api_key = fields.shift_remove("api_key").flatten();
    let thresholds = fields.shift_remove("thresholds").flatten();
    if !fields.is_empty() {
        let paths = fields
            .keys()
            .map(|key| format!("{PARAMS_PATH}.{key}"))
            .collect();
        return Err(ConfigError::Unsupported { paths });
    }
    Ok(AzureContentSafetyParams {
        endpoint: text(endpoint, "endpoint")?,
        api_key: SecretString::from(text(api_key, "api_key")?),
        thresholds: severity_thresholds(thresholds)?,
    })
}

fn text(value: Option<RawParam>, key: &str) -> Result<String, ConfigError> {
    let Some(RawParam::Text(text)) = value else {
        return Err(ConfigError::InvalidScalar {
            path: format!("{PARAMS_PATH}.{key}"),
            value: false,
        });
    };
    Ok(text)
}

// thresholds=None keeps the class defaults, as an absent key does
fn severity_thresholds(
    value: Option<RawParam>,
) -> Result<Option<BTreeMap<String, i64>>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawParam::Thresholds(thresholds)) => Ok(Some(thresholds)),
        Some(RawParam::Text(_) | RawParam::Other(_)) => Err(ConfigError::InvalidScalar {
            path: format!("{PARAMS_PATH}.thresholds"),
            value: false,
        }),
    }
}
