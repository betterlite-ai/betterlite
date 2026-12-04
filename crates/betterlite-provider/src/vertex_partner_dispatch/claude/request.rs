use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{Future, ready};

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::option_primitives::OptionDefaults;
use betterlite_anthropic::params::DEFAULT_MAX_TOKENS;
use betterlite_anthropic::request::{AnthropicRequest, BillingHeader};
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog, UnknownFields};
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, NameNormalizers};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::anthropic_results::tool_result::FileBlocks;
use betterlite_prompts::arguments::json::Object as PromptObject;
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use betterlite_vertex::model_policy::error::VertexAiError;
use indexmap::IndexMap;
use serde_json::Value;
use uuid::Uuid;

use super::super::HandlerCall;

pub(super) async fn prepare(
    call: &HandlerCall,
) -> Result<betterlite_anthropic::request::PreparedRequest, VertexAiError> {
    let runtime = Runtime::new()?;
    let mut keys = ModelCostKeys::default();
    let resolution = ResolutionContext {
        catalog: &runtime.catalog,
        known_model_names: &runtime.empty_names,
        custom_providers: &runtime.empty_names,
        environment: &runtime.empty_environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let mut capabilities = CapabilityEnvironment {
        metadata: MetadataEnvironment {
            model_cost: &runtime.model_cost.entries,
            vertex: &runtime.model_cost.vertex,
            generalizations: &runtime.catalog.generalizations,
            resolution: &resolution,
            normalizers: NameNormalizers {
                bedrock_base_model: get_bedrock_base_model,
                bedrock_routing_prefix: strip_bedrock_routing_prefix,
                mantle_region_split: betterlite_bedrock::mantle_inputs::region::split_region_prefix,
            },
        },
        keys: &mut keys,
        dynamic: &NoDynamicMetadata,
        hf: &runtime.hf,
        provider_catalog: &runtime.provider_catalog,
        provider_generation: 0,
    };
    let catalogs = CatalogSources {
        patterns: &runtime.patterns,
        runtime: &runtime.source,
        packaged: &runtime.source,
    };
    let fetcher = NoRemoteMedia;
    let blocks = NoFileBlocks;
    let new_id = || Uuid::new_v4().to_string();
    let prompts = PromptDeps {
        fetcher: &fetcher,
        blocks: &blocks,
        new_id: &new_id,
    };
    let messages = serde_json::to_value(&call.messages)
        .and_then(serde_json::from_value)
        .map_err(super::super::http::internal_error)?;
    let optional_params = index_options(&call.optional_params)?;
    let defaults = OptionDefaults::default();
    let request = AnthropicRequest {
        model: &call.model,
        custom_llm_provider: Some("vertex_ai"),
        messages,
        optional_params,
        litellm_params: IndexMap::new(),
        headers: AnthropicHeaders {
            values: call.headers.clone().into_iter().collect(),
        },
        defaults: &defaults,
        catalog: &runtime.catalog,
        default_chat_max_tokens: DEFAULT_MAX_TOKENS,
        billing_header: BillingHeader::Strip,
        modify_params: false,
        global_drop_params: false,
    };
    betterlite_vertex::vertex_claude_chat::request::prepare(
        request,
        &mut capabilities,
        &catalogs,
        &prompts,
    )
    .await
    .map_err(|error| VertexAiError {
        status_code: error.status_code().unwrap_or(500),
        message: error.to_string(),
        headers: None,
    })
}

struct Runtime {
    catalog: ModelCatalog,
    model_cost: ModelCostMap,
    patterns: CandidatePatterns,
    source: RawCatalog,
    provider_catalog: Catalog,
    empty_names: BTreeSet<String>,
    empty_environment: BTreeMap<String, String>,
    hf: HfConfigClient<NoHfConfig>,
}

impl Runtime {
    fn new() -> Result<Self, VertexAiError> {
        let bytes =
            (BundledCatalog::default().asset)().map_err(super::super::http::internal_error)?;
        Ok(Self {
            catalog: ModelCatalog::parse(&bytes, UnknownFields::Warn)
                .map_err(super::super::http::internal_error)?,
            model_cost: ModelCostMap::parse(&bytes).map_err(super::super::http::internal_error)?,
            patterns: CandidatePatterns::new().map_err(super::super::http::internal_error)?,
            source: serde_json::from_slice(&bytes).map_err(super::super::http::internal_error)?,
            provider_catalog: Catalog::new(),
            empty_names: BTreeSet::new(),
            empty_environment: BTreeMap::new(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
        })
    }
}

struct NoRemoteMedia;

impl RemoteMediaFetcher for NoRemoteMedia {
    fn convert_url(
        &self,
        url: &str,
    ) -> impl Future<Output = Result<String, ImageFetchError>> + Send {
        ready(Err(ImageFetchError::Disabled {
            url: url.to_owned(),
        }))
    }

    async fn convert_urls(&self, urls: &[String]) -> Result<Vec<String>, ImageFetchError> {
        match urls.first() {
            Some(url) => self.convert_url(url).await.map(|url| vec![url]),
            None => Ok(Vec::new()),
        }
    }
}

struct NoFileBlocks;

impl FileBlocks for NoFileBlocks {
    type Failure = Infallible;

    fn file_block(&self, _element: &PromptObject) -> Result<PromptObject, Self::Failure> {
        Ok(PromptObject::new())
    }
}

fn index_options(
    options: &betterlite_openai::openai_base_config::Object,
) -> Result<IndexMap<String, betterlite_models::decisions::Json>, VertexAiError> {
    serde_json::from_value(Value::Object(options.clone()))
        .map_err(super::super::http::internal_error)
}
