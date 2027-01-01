use betterlite_tokenizer::count::{Counter, error::CountError, runtime::runtime_counter};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};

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
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::reload::CatalogInput;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_models::{decisions::Json, model_catalog_keys::ModelCostKeys};
use betterlite_openai::completion_chat_bridge::reasoning::KeyCache;
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::Hub;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_tokenizer::engine::Engine;
use betterlite_tokenizer::engine::assets::bundled;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::context::{self, CatalogLookup};
use crate::anthropic_dispatch::base::Globals;
use crate::anthropic_dispatch::gateway::logging::TracingStreamLogger;
use crate::bedrock_dispatch::runtime::BedrockRuntime;
use crate::bedrock_dispatch::transform::{Inputs, Payload, assemble};
use crate::operation::OperationError;
use crate::self_hosted_dispatch::runtime::MediaSource;

pub struct AnthropicBases {
    pub globals: Globals,
    pub use_bearer_for_custom_base: bool,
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
            use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
        }
    }
}

pub struct RequestFlags {
    pub modify_params: bool,
    pub disable_add_prefix_to_prompt: bool,
}

// LiteLLM's finalized litellm.model_cost, each alias a key of its own, and the case-folded key index it keeps until the next swap
#[derive(Debug, Default)]
pub struct LiveCostMap {
    pub map: Arc<ModelCostMap>,
    pub keys: Mutex<ModelCostKeys>,
}

pub struct CapabilityCatalogs {
    pub raw: CatalogDerived<RawCatalog>,
    pub cost: CatalogDerived<LiveCostMap>,
    pub packaged: Arc<RawCatalog>,
    pub packaged_snapshot: Arc<CatalogSnapshot>,
}

pub struct RuntimeCatalogs {
    pub model_cost: Arc<CatalogStore>,
    pub capabilities: Arc<CapabilityCatalogs>,
}

impl<Source: CatalogInput> From<Arc<Source>> for RuntimeCatalogs {
    fn from(source: Arc<Source>) -> Self {
        Self {
            model_cost: source.into_store(),
            capabilities: Arc::default(),
        }
    }
}

pub struct AnthropicRuntime {
    pub counter: Counter,
    pub bedrock: Option<BedrockRuntime>,
    pub bases: AnthropicBases,
    pub beta: Arc<BetaConfigLoader>,
    pub patterns: CandidatePatterns,
    pub catalog_store: Arc<CatalogStore>,
    // Azure's case-insensitive lookup needs the declaration order of the active catalog.
    pub catalog_keys: KeyCache,
    pub catalogs: Arc<CapabilityCatalogs>,
    // the Bedrock credentials stage routes on the map the runtime was built with (docs/deviations/B10413.yaml)
    pub map: Arc<ModelCostMap>,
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
    pub secrets: LiveSecrets,
}

impl fmt::Debug for AnthropicRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicRuntime").finish_non_exhaustive()
    }
}

impl AnthropicRuntime {
    #[rustfmt::skip]
    pub(crate) async fn bedrock_payload(&self, inputs: &Inputs<'_>, snapshot: &Arc<CatalogSnapshot>, mantle: Option<MantleEndpoint>) -> Result<Payload, OperationError> {
        let loaded = context::catalogs(self, Arc::clone(snapshot));
        let mut resolution = loaded.resolution();
        resolution.policies.mantle = mantle;
        let mut keys = ModelCostKeys::default();
        let lookup = CatalogLookup { sources: loaded.sources(), metadata: loaded.metadata(&resolution), hf: &self.hf, keys: &loaded.cost.keys };
        let mut capabilities = loaded.capability_environment(&resolution, &mut keys);
        assemble(inputs, self, &mut capabilities, &lookup).await
    }

    pub fn new<Source>(
        config: &Config,
        media_source: &dyn MediaSource,
        catalog: Source,
        beta: Arc<BetaConfigLoader>,
        secrets: LiveSecrets,
    ) -> Result<Self, RuntimeError>
    where
        RuntimeCatalogs: From<Source>,
    {
        let media = media_source.media_client(config);
        let sources = RuntimeCatalogs::from(catalog);
        let options = &config.sections.anthropic_option_primitives;
        let built = sources.model_cost.load();
        Ok(Self {
            counter: runtime_counter(config, &media.client, &sources.model_cost)?,
            map: Arc::clone(&sources.capabilities.model_cost(&built).map),
            bedrock: None,
            bases: AnthropicBases::new(config),
            beta,
            catalog_store: sources.model_cost,
            catalog_keys: KeyCache::default(),
            patterns: CandidatePatterns::new()?,
            catalogs: sources.capabilities,
            provider_catalog: Catalog::new(),
            environment: environment(config),
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            credentials: GlobalCredentials::from(config),
            defaults: option_defaults(&options.litellm_settings),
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
            max_error_body_bytes: media.client.limits.body_bytes,
            fetcher: media.fetcher(config)?,
            secrets,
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
