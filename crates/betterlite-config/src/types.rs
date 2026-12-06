use std::collections::BTreeMap;
use std::fmt;

use betterlite_reporting::safe_proxy_config::ConfigObject;
use betterlite_secrets::secret_codec::CipherSettings;
use secrecy::SecretString;
use serde::Deserialize;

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
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LoadedDocument")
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

impl LoadedDocument {
    pub fn from_source(source: &str) -> Result<Self, ConfigError> {
        let values = serde_saphyr::from_str::<Option<ConfigObject>>(source)
            .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?
            .unwrap_or_default();
        let view = serde_saphyr::from_str::<Option<DocumentView>>(source)
            .map_err(|yaml_error| ConfigError::Yaml { source: yaml_error })?
            .unwrap_or_default();
        Ok(Self {
            values,
            general_settings: view.general_settings,
        })
    }
}

// the bug report reads general_settings as plain data, and the typed view lifts it out of the document map
#[derive(Default, Deserialize)]
struct DocumentView {
    #[serde(default)]
    general_settings: ConfigObject,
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
