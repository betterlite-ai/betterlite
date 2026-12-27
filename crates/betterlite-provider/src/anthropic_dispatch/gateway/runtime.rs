use super::context;
use crate::anthropic_dispatch::base::Globals;
use crate::anthropic_dispatch::gateway::logging::TracingStreamLogger;
use crate::bedrock_dispatch::runtime::{BedrockRuntime, user_urls};
use crate::bedrock_dispatch::transform::{Inputs, Payload, assemble};
use crate::operation::OperationError;
use crate::prepared::deployment::StreamPrices;
use betterlite_anthropic::{credentials::AnthropicSettings, option_primitives::OptionDefaults};
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::cost_adjustments::{AdjustmentEntry, MarginFieldEntry, Settings};
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::anthropic_completion::OptionValues;
use betterlite_config::sections::anthropic_option_primitives::OptionValues as PrimitiveOptionValues;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_core::api::{anthropic_beta_config::BetaConfigLoader, api_boundaries::ApiLimits};
use betterlite_core::cost::completion::lookup::CatalogLookup as Prices;
use betterlite_core::cost::completion::lookup::{LookupError, LookupSettings, NoHfConfig};
use betterlite_http::{proxy::ProxiedClient, user_url::validate::SystemResolver};
use betterlite_models::catalog::{BundledCatalog, CatalogError, ModelCatalog};
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, ModelCostMapError};
use betterlite_models::provider_defaults_a::policies::{MantleEndpoint, ProviderPolicies};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::{decisions::Json, model_catalog_keys::ModelCostKeys};
use betterlite_prompts::factory::{PromptFactory, hub::Hub};
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_tokenizer::count::{Counter, error::CountError, runtime::runtime_counter};
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use betterlite_tokenizer::engine::{Engine, assets::bundled, error::EngineError};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
pub struct AnthropicBases {
    pub globals: Globals,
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
        }
    }
}
pub struct RequestFlags {
    pub modify_params: bool,
    pub disable_add_prefix_to_prompt: bool,
}
type MediaFetcher = Fetcher<SystemResolver>;
pub struct AnthropicRuntime {
    pub counter: Counter,
    pub bedrock: Option<BedrockRuntime>,
    pub bases: AnthropicBases,
    pub settings: AnthropicSettings,
    pub beta: Arc<BetaConfigLoader>,
    pub catalog: Arc<ModelCatalog>,
    pub stream_prices: StreamPrices,
    pub lookup: Prices,
    pub adjustments: Settings,
    pub database: TimeZoneDatabase,
    pub map: ModelCostMap,
    pub patterns: CandidatePatterns,
    pub source: RawCatalog,
    pub provider_catalog: Catalog,
    pub environment: BTreeMap<String, String>,
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub credentials: GlobalCredentials,
    pub fetcher: MediaFetcher,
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
    pub(crate) async fn bedrock_payload(&self, inputs: &Inputs<'_>, mantle: Option<MantleEndpoint>) -> Result<Payload, OperationError> {
        let mut resolution = context::resolution(self);
        resolution.policies.mantle = mantle;
        let mut keys = ModelCostKeys::default();
        let catalogs = context::catalogs(self);
        let mut capabilities = context::capability_environment(self, &resolution, &mut keys);
        assemble(inputs, self, &mut capabilities, &catalogs).await
    }
    pub(crate) fn adjust(&self, cost: Decimal) -> Option<Decimal> {
        let margins = &self.adjustments.cost_margin_config;
        let discount = self.adjustments.cost_discount_config.get("openai");
        let margin = margins.get("openai").or_else(|| margins.get("global"));
        let field = |entry| match entry {
            MarginFieldEntry::Absent => Decimal::ZERO,
            MarginFieldEntry::Number(value) => value,
        };
        let amount = |entry: Option<&AdjustmentEntry>, base: Decimal| match entry.copied() {
            Some(AdjustmentEntry::Percent(rate)) => base.checked_mul(rate),
            Some(AdjustmentEntry::Split {
                percentage,
                fixed_amount,
            }) => {
                let variable = base.checked_mul(field(percentage))?;
                variable.checked_add(field(fixed_amount))
            }
            Some(AdjustmentEntry::Unsupported) | None => Some(Decimal::ZERO),
        };
        let net = cost.checked_sub(amount(discount, cost)?)?;
        net.checked_add(amount(margin, net)?)
    }
    pub fn new(
        config: &Config,
        client: &ProxiedClient,
        catalog: Arc<ModelCatalog>,
        beta: Arc<BetaConfigLoader>,
        secrets: LiveSecrets,
    ) -> Result<Self, RuntimeError> {
        let bytes = (BundledCatalog::default().asset)()?;
        let options = &config.sections.anthropic_option_primitives;
        Ok(Self {
            counter: runtime_counter(config, &Arc::new(client.clone()), &catalog)?,
            bedrock: None,
            bases: AnthropicBases::new(config),
            settings: settings(config),
            beta,
            lookup: prices(config, &bytes, Arc::clone(&catalog))?,
            catalog,
            stream_prices: StreamPrices::from_config(config),
            map: ModelCostMap::parse(&bytes)?,
            patterns: CandidatePatterns::new()?,
            source: serde_json::from_slice(&bytes)?,
            adjustments: config.sections.cost_adjustments.clone(),
            database: TimeZoneDatabase::bundled(),
            provider_catalog: Catalog::new(),
            environment: environment(config),
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            credentials: GlobalCredentials::from(config),
            fetcher: fetcher(config, client)?,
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
            max_error_body_bytes: client.limits.body_bytes,
            secrets,
        })
    }
}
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
fn prices(config: &Config, raw: &[u8], catalog: Arc<ModelCatalog>) -> Result<Prices, LookupError> {
    let settings = LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: environment(config),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(config),
        normalizers: name_normalizers(),
    };
    Prices::new(raw, catalog, settings)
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
        .filter_map(|(key, value)| Some((key.clone(), value.as_ref()?.expose_secret().to_owned())))
        .collect()
}
fn fetcher(config: &Config, client: &ProxiedClient) -> Result<MediaFetcher, RuntimeError> {
    Ok(Fetcher::new(
        client.clone(),
        user_urls(config),
        config.sections.image_url_download.max_download_size_mb,
        Arc::new(|| system_instant().timestamp),
    )?)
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
    Lookup(#[from] LookupError),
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
