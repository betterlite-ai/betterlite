use std::collections::BTreeMap;
use std::fmt;

use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secrets::secret_codec::CipherSettings;
use secrecy::SecretString;
use serde::de::{DeserializeSeed, Error as DeserializeError, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Number;
use serde_saphyr::{DuplicateKeyPolicy, MergeKeyPolicy, Spanned, Tagged};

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
        // validate with Merge first: LastWins collapses duplicate integer keys before the visitor
        if let Err(yaml_error) = serde_saphyr::from_str_with_options::<Option<ConfigObject>>(
            source,
            serde_saphyr::options! {
                merge_keys: MergeKeyPolicy::Merge,
            },
        ) {
            return Err(ConfigError::Yaml { source: yaml_error });
        }
        let options = serde_saphyr::options! {
            duplicate_keys: DuplicateKeyPolicy::LastWins,
            merge_keys: MergeKeyPolicy::AsOrdinary,
        };
        // ast-grep-ignore: no-long-names - serde_saphyr's only seed entry point
        let parsed = serde_saphyr::with_deserializer_from_str_with_options(
            source,
            options,
            |deserializer| DocumentSeed(source).deserialize(deserializer),
        )
        .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?;
        let ConfigValue::Object(values) = parsed else {
            return Ok(Self::default());
        };
        let general_settings = general_settings_from(&values);
        Ok(Self {
            values,
            general_settings,
        })
    }
}

fn general_settings_from(values: &ConfigObject) -> ConfigObject {
    let Some(ConfigValue::Object(settings)) = values.get("general_settings") else {
        return ConfigObject::default();
    };
    settings.clone()
}

struct DocumentSeed<'a>(&'a str);

// ast-grep-ignore: no-custom-serde
impl<'de> DeserializeSeed<'de> for DocumentSeed<'_> {
    type Value = ConfigValue;

    // ast-grep-ignore: no-custom-serde
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

// ast-grep-ignore: no-custom-serde
impl<'de> Visitor<'de> for DocumentSeed<'_> {
    type Value = ConfigValue;

    #[cfg_attr(test, mutants::skip)]
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML value")
    }
    fn visit_unit<E: DeserializeError>(self) -> Result<Self::Value, E> {
        Ok(ConfigValue::Null)
    }
    fn visit_bool<E: DeserializeError>(self, value: bool) -> Result<Self::Value, E> {
        Ok(ConfigValue::Bool(value))
    }
    fn visit_i64<E: DeserializeError>(self, value: i64) -> Result<Self::Value, E> {
        Ok(ConfigValue::Number(Number::from(value)))
    }
    fn visit_u64<E: DeserializeError>(self, value: u64) -> Result<Self::Value, E> {
        Ok(ConfigValue::Number(Number::from(value)))
    }
    fn visit_f64<E: DeserializeError>(self, value: f64) -> Result<Self::Value, E> {
        Number::from_f64(value)
            .map(ConfigValue::Number)
            .ok_or_else(|| E::custom("non-finite float"))
    }
    fn visit_str<E: DeserializeError>(self, value: &str) -> Result<Self::Value, E> {
        Ok(ConfigValue::Text(value.to_owned()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(DocumentSeed(self.0))? {
            items.push(item);
        }
        Ok(ConfigValue::List(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut merged = ConfigObject::new();
        let mut own = ConfigObject::new();
        while let Some(entry) = map.next_key::<Spanned<Tagged<String>>>()? {
            let is_merge = entry.value.0 == MERGE_KEY && is_merge_key(self.0, &entry);
            let key = entry.value.0;
            let value = map.next_value_seed(DocumentSeed(self.0))?;
            if is_merge {
                append_merge::<A::Error>(&mut merged, value)?;
            } else {
                if own.contains_key(&key) {
                    return Err(A::Error::custom(format!("duplicate mapping key: {key}")));
                }
                own.insert(key, value);
            }
        }
        merged.extend(own);
        Ok(ConfigValue::Object(merged))
    }
}

fn is_merge_key(source: &str, key: &Spanned<Tagged<String>>) -> bool {
    match key.value.1.as_deref() {
        Some(tag) => tag == "tag:yaml.org,2002:merge",
        None => {
            let Some(offset) = key.defined.span().byte_offset() else {
                return false;
            };
            let Ok(start) = usize::try_from(offset) else {
                return false;
            };
            source.get(start..start.saturating_add(MERGE_KEY.len())) == Some(MERGE_KEY)
        }
    }
}

fn append_merge<E: DeserializeError>(dst: &mut ConfigObject, value: ConfigValue) -> Result<(), E> {
    match value {
        ConfigValue::Object(entries) => dst.extend(entries),
        ConfigValue::List(items) => {
            for item in items.into_iter().rev() {
                let ConfigValue::Object(entries) = item else {
                    return Err(E::custom(MERGE_VALUE_ERROR));
                };
                dst.extend(entries);
            }
        }
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::Text(_) => return Err(E::custom(MERGE_VALUE_ERROR)),
    }
    Ok(())
}

const MERGE_VALUE_ERROR: &str = "expected a mapping or a sequence of mappings for this merge key";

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
