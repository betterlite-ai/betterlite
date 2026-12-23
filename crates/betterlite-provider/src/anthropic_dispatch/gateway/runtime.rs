use betterlite_tokenizer::count::{Counter, error::CountError, runtime::runtime_counter};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::option_primitives::OptionDefaults;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::anthropic_completion::OptionValues;
use betterlite_config::sections::anthropic_option_primitives::OptionValues as PrimitiveOptionValues;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::catalog::{BundledCatalog, CatalogError, ModelCatalog};
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, ModelCostMapError};
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::{decisions::Json, model_catalog_keys::ModelCostKeys};
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::Hub;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_tokenizer::engine::Engine;
use betterlite_tokenizer::engine::assets::bundled;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::context;
use crate::anthropic_dispatch::base::{Environment, Globals};
use crate::anthropic_dispatch::gateway::logging::TracingStreamLogger;
use crate::bedrock_dispatch::runtime::{BedrockRuntime, user_urls};
use crate::bedrock_dispatch::transform::{Inputs, Payload, assemble};
use crate::operation::OperationError;

pub struct AnthropicBases {
    pub globals: Globals,
    pub environment: Environment,
    pub disable_suffix: bool,
}

impl AnthropicBases {
    #[must_use]
    pub fn new(config: &Config) -> Self {
        let sdk = &config.sections.resource_sdk_settings;
        let credentials = &config.sections.anthropic_credentials;
        Self {
            globals: Globals {
                api_base: sdk.api_base.clone(),
                anthropic_key: credentials.anthropic_key.clone(),
                api_key: sdk.api_key.clone(),
            },
            environment: Environment {
                api_base: Some(credentials.api_base.clone()),
                base_url: None,
                api_key: credentials.api_key.clone(),
            },
            disable_suffix: credentials.disable_url_suffix,
        }
    }
}

pub struct RequestFlags {
    pub modify_params: bool,
    pub disable_add_prefix_to_prompt: bool,
}
pub struct AnthropicRuntime {
    pub counter: Counter,
    pub bedrock: Option<BedrockRuntime>,
    pub bases: AnthropicBases,
    pub settings: AnthropicSettings,
    pub beta: Arc<BetaConfigLoader>,
    pub catalog: Arc<ModelCatalog>,
    pub map: ModelCostMap,
    pub patterns: CandidatePatterns,
    pub source: RawCatalog,
    pub provider_catalog: Catalog,
    pub environment: BTreeMap<String, String>,
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub credentials: GlobalCredentials,
    pub fetcher: Fetcher<SystemResolver>,
    pub defaults: OptionDefaults,
    pub legacy_defaults: OptionValues,
    pub budgets: Budgets,
    pub max_tokens: i64,
    pub request_flags: RequestFlags,
    pub redactor: Redactor,
    pub engine: Engine,
    pub new_id: fn() -> String,
    pub custom_prompts: BTreeMap<String, Json>,
    pub prompt_factory: PromptFactory,
    pub hf: HfConfigClient<NoHfConfig>,
    pub stream_logger: TracingStreamLogger,
    pub max_event_bytes: usize,
    pub max_error_body_bytes: usize,
}

impl fmt::Debug for AnthropicRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicRuntime").finish_non_exhaustive()
    }
}

impl AnthropicRuntime {
    #[rustfmt::skip]
    pub(crate) async fn bedrock_payload(&self, inputs: &Inputs<'_>, mantle: Option<MantleEndpoint>) -> Result<Payload, OperationError> {
        let mut resolution = context::resolution(self);
        resolution.policies.mantle = mantle;
        let mut keys = ModelCostKeys::default();
        let catalogs = context::catalogs(self);
        let mut capabilities = context::capability_environment(self, &resolution, &mut keys);
        assemble(inputs, self, &mut capabilities, &catalogs).await
    }

    pub fn new(
        config: &Config,
        client: &ProxiedClient,
        catalog: Arc<ModelCatalog>,
        beta: Arc<BetaConfigLoader>,
    ) -> Result<Self, RuntimeError> {
        let (map, source, patterns) = bundled_catalogs()?;
        let options = &config.sections.anthropic_option_primitives;
        let defaults = option_defaults(&options.litellm_settings);
        Ok(Self {
            counter: runtime_counter(config, &Arc::new(client.clone()), &catalog)?,
            bedrock: None,
            bases: AnthropicBases::new(config),
            settings: settings(config),
            beta,
            catalog,
            map,
            patterns,
            source,
            provider_catalog: Catalog::new(),
            environment: environment(config),
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            credentials: GlobalCredentials::from(config),
            fetcher: fetcher(config, client)?,
            defaults,
            legacy_defaults: legacy_defaults(config),
            budgets: config.sections.anthropic_capability_catalog,
            max_tokens: options.default_chat_max_tokens,
            request_flags: request_flags(config),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            engine: engine()?,
            new_id: || Uuid::new_v4().to_string(),
            custom_prompts: BTreeMap::new(),
            prompt_factory: prompt_factory(),
            hf: hf(),
            stream_logger: TracingStreamLogger,
            max_event_bytes: ApiLimits::default().max_event_bytes,
            max_error_body_bytes: client.limits.body_bytes,
        })
    }
}

// The legacy surface keeps the raw option values; the Messages surface reads the typed defaults instead.
fn legacy_defaults(config: &Config) -> OptionValues {
    config
        .sections
        .anthropic_completion
        .litellm_settings
        .clone()
}

// Both flags change how a request is assembled, and neither is per call.
const fn request_flags(config: &Config) -> RequestFlags {
    let inner = &config.sections.anthropic_response.inner;
    RequestFlags {
        modify_params: config.litellm_settings.modify_params,
        disable_add_prefix_to_prompt: inner.global_disable_prefix,
    }
}

#[must_use]
pub fn beta_config(config: &Config, client: &ProxiedClient) -> BetaConfigLoader {
    BetaConfigLoader::new(
        client.clone(),
        config.sections.anthropic_beta_config.clone(),
        ApiLimits::default(),
    )
}

// The Messages surface never reads the legacy prompt factory, so its hub never resolves.
const fn prompt_factory() -> PromptFactory {
    PromptFactory {
        cache: Mutex::new(BTreeMap::new()),
        hub: Hub::Unreachable,
    }
}

fn hf() -> HfConfigClient<NoHfConfig> {
    HfConfigClient {
        client: NoHfConfig,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    }
}

fn settings(config: &Config) -> AnthropicSettings {
    let credentials = &config.sections.anthropic_credentials;
    AnthropicSettings {
        api_key: credentials.api_key.clone(),
        auth_token: credentials.auth_token.clone(),
        api_base: credentials.api_base.clone(),
        use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
        anthropic_version: AnthropicSettings::default().anthropic_version,
    }
}

fn bundled_catalogs() -> Result<(ModelCostMap, RawCatalog, CandidatePatterns), RuntimeError> {
    let bytes = (BundledCatalog::default().asset)()?;
    let source = serde_json::from_slice(&bytes)?;
    let patterns = CandidatePatterns::new()?;
    Ok((ModelCostMap::parse(&bytes)?, source, patterns))
}

fn engine() -> Result<Engine, RuntimeError> {
    let encoding = Encoding::Cl100kBase;
    let vocabulary = bundled(encoding).ok_or(RuntimeError::MissingVocabulary)?;
    let engine = TiktokenEngine::from_bpe_file(encoding, &vocabulary)?;
    Ok(Engine::Tiktoken(Arc::new(engine)))
}

fn environment(config: &Config) -> BTreeMap<String, String> {
    config
        .environment_variables
        .iter()
        .filter_map(|(name, value)| {
            value
                .as_ref()
                .map(|secret| (name.clone(), secret.expose_secret().to_owned()))
        })
        .collect()
}

fn fetcher(
    config: &Config,
    client: &ProxiedClient,
) -> Result<Fetcher<SystemResolver>, RuntimeError> {
    let max_download_size_mb = config.sections.image_url_download.max_download_size_mb;
    let fetcher = Fetcher::new(
        client.clone(),
        user_urls(config),
        max_download_size_mb,
        Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
        }),
    )?;
    Ok(fetcher)
}

fn option_defaults(values: &PrimitiveOptionValues) -> OptionDefaults {
    OptionDefaults {
        max_tokens: values.max_tokens,
        stop_sequences: values.stop_sequences.clone(),
        temperature: values.temperature.and_then(serde_json::Number::from_f64),
        top_p: values.top_p.and_then(serde_json::Number::from_f64),
        top_k: values.top_k,
        metadata: values.metadata.clone(),
        system: values.system.clone(),
    }
}

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Count(#[from] CountError),
    #[error(transparent)]
    CostMap(#[from] ModelCostMapError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    CatalogJson(#[from] serde_json::Error),
    #[error(transparent)]
    Patterns(#[from] CatalogLookupError),
    #[error(transparent)]
    Fetch(#[from] CacheError),
    #[error(transparent)]
    Redact(#[from] RedactionError),
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error("the bundled cl100k vocabulary is missing")]
    MissingVocabulary,
}
