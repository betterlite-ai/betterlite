use std::collections::BTreeMap;
use std::fmt;

use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secrets::secret_codec::CipherSettings;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::Error as DeserializeError;

use crate::loader::ConfigError;
use crate::sections::Sections;
use crate::sections::fallback_plans::chains::FallbackTarget;
use crate::tls::VerifySetting;

// a config snapshot travels inside async futures, so the fields nothing reads whole are boxed
#[derive(Debug, Clone)]
pub struct Config {
    pub model_list: Vec<ModelDeployment>,
    pub general_settings: Box<GeneralSettings>,
    pub router_settings: Box<RouterSettings>,
    pub litellm_settings: LiteLlmSettings,
    pub environment_variables: BTreeMap<String, Option<SecretString>>,
    // the loaded document's top-level map and general_settings as plain data, for the bug report snapshot
    pub document: Box<LoadedDocument>,
    // boxed: futures holding a loaded Config would otherwise carry all of Sections and cross clippy's 16384-byte large_futures limit
    pub sections: Box<Sections>,
}

#[derive(Clone, Default)]
pub struct LoadedDocument {
    pub values: ConfigObject,
    pub general_settings: ConfigObject,
}

// the document feeds the bug report, so printing it would put every loaded key into the shared config debug snapshots
impl fmt::Debug for LoadedDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LoadedDocument")
    }
}

// the converted sections and the document copy the loader makes while it parses the file
#[derive(Debug)]
pub struct Loaded {
    pub sections: Sections,
    pub document: LoadedDocument,
}

impl Loaded {
    // the document is parsed after the loader's unknown-key check, so the copy cannot hide an unsupported key
    pub fn load(sections: Sections, source: &str) -> Result<Self, ConfigError> {
        Ok(Self {
            sections,
            document: LoadedDocument::from_source(source)?,
        })
    }
}

const MERGE_KEY: &str = "<<";

impl LoadedDocument {
    pub fn from_source(source: &str) -> Result<Self, ConfigError> {
        let options = serde_saphyr::options! {
            merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        };
        let parsed = serde_saphyr::from_str_with_options::<Option<ConfigObject>>(source, options)
            .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?
            .unwrap_or_default();
        let values = flatten_object(parsed)?;
        let general_settings = general_settings_from(&values);
        Ok(Self {
            values,
            general_settings,
        })
    }
}

fn general_settings_from(values: &ConfigObject) -> ConfigObject {
    match values.get("general_settings") {
        Some(ConfigValue::Object(settings)) => settings.clone(),
        Some(
            ConfigValue::Null
            | ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        )
        | None => ConfigObject::default(),
    }
}

fn flatten_value(value: ConfigValue) -> Result<ConfigValue, ConfigError> {
    match value {
        ConfigValue::Null => Ok(ConfigValue::Null),
        ConfigValue::Bool(flag) => Ok(ConfigValue::Bool(flag)),
        ConfigValue::Number(number) => Ok(ConfigValue::Number(number)),
        ConfigValue::Text(text) => Ok(ConfigValue::Text(text)),
        ConfigValue::List(items) => {
            let flattened = items
                .into_iter()
                .map(flatten_value)
                .collect::<Result<Vec<_>, ConfigError>>()?;
            Ok(ConfigValue::List(flattened))
        }
        ConfigValue::Object(object) => Ok(ConfigValue::Object(flatten_object(object)?)),
    }
}

fn flatten_object(object: ConfigObject) -> Result<ConfigObject, ConfigError> {
    let mut merged = ConfigObject::new();
    let mut own = Vec::new();
    for (key, value) in object {
        let flattened = flatten_value(value)?;
        if key == MERGE_KEY {
            append_merge(&mut merged, flattened)?;
        } else {
            own.push((key, flattened));
        }
    }
    for (key, value) in own {
        merged.insert(key, value);
    }
    Ok(merged)
}

fn append_merge(target: &mut ConfigObject, value: ConfigValue) -> Result<(), ConfigError> {
    match value {
        ConfigValue::Object(entries) => {
            append_entries(target, entries);
            Ok(())
        }
        ConfigValue::List(items) => append_merge_list(target, items),
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::Text(_) => Err(merge_error()),
    }
}

fn append_merge_list(
    target: &mut ConfigObject,
    items: Vec<ConfigValue>,
) -> Result<(), ConfigError> {
    for item in items.into_iter().rev() {
        let ConfigValue::Object(entries) = item else {
            return Err(merge_error());
        };
        append_entries(target, entries);
    }
    Ok(())
}

fn append_entries(target: &mut ConfigObject, entries: ConfigObject) {
    for (key, value) in entries {
        target.insert(key, value);
    }
}

fn merge_error() -> ConfigError {
    ConfigError::Yaml {
        source: <serde_saphyr::Error as DeserializeError>::custom(
            "expected a mapping or a sequence of mappings for this merge key",
        ),
    }
}

#[derive(Debug, Clone)]
pub struct ModelDeployment {
    pub model_name: String,
    pub litellm_params: LiteLlmParams,
    pub model_info: ModelInfo,
}

#[derive(Debug, Clone)]
pub struct LiteLlmParams {
    pub ssl_verify: Option<bool>,
    pub model: Option<String>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub api_version: Option<String>,
    pub timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub max_retries: Option<u32>,
    pub rpm: Option<u32>,
    pub tpm: Option<u32>,
    pub weight: Option<u32>,
}

#[derive(Clone, Default)]
pub struct ModelInfo {
    pub id: Option<String>,
    pub access_groups: Vec<String>,
}

// Empty groups add no catalog metadata; keep existing config debug snapshots unchanged in that case.
impl fmt::Debug for ModelInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut info = f.debug_struct("ModelInfo");
        info.field("id", &self.id);
        if !self.access_groups.is_empty() {
            info.field("access_groups", &self.access_groups);
        }
        info.finish()
    }
}

#[derive(Debug, Clone)]
pub struct GeneralSettings {
    pub cipher: CipherSettings,
    pub master_key: Option<SecretString>,
}

#[derive(Debug, Clone, Default)]
pub struct RouterSettings {
    pub routing_strategy: Option<RoutingStrategy>,
    pub num_retries: Option<u32>,
    pub timeout: Option<f64>,
    pub allowed_fails: Option<u32>,
    pub cooldown_time: Option<f64>,
    pub fallbacks: Vec<RouterFallback>,
}
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RoutingStrategy {
    SimpleShuffle,
    LeastBusy,
    UsageBasedRouting,
    LatencyBasedRouting,
    CostBasedRouting,
    UsageBasedRoutingV2,
    Lar1,
}
pub type RouterFallback = BTreeMap<String, Vec<FallbackTarget>>;

#[derive(Debug, Clone, Copy, Default)]
pub struct ProxyTrust {
    pub aiohttp_trust_env: bool,
    pub disable_aiohttp_trust_env: bool,
}

#[derive(Debug, Clone)]
pub struct LiteLlmSettings {
    pub ssl_verify: Option<VerifySetting>,
    pub ssl_certificate: Option<String>,
    pub http2: Option<bool>,
    pub ssl_ecdh_curve: Option<String>,
    pub ssl_security_level: Option<String>,
    pub num_retries: Option<u32>,
    pub request_timeout: Option<f64>,
    pub drop_params: Option<bool>,
    pub gemini_live_defer_setup: bool,
    pub proxy_trust: ProxyTrust,
    pub bedrock_metadata_fields: Vec<String>,
    pub modify_params: bool,
    pub default_max_tokens: i64,
}
