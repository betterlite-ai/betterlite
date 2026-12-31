use super::super::http::{convert, internal_error};
use crate::anthropic_dispatch::gateway::files::{Files, prefetch};
use crate::anthropic_dispatch::gateway::runtime::LiveCostMap;
use betterlite_anthropic::request::PreparedRequest;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_config::sections::image_url_download::Settings as ImageSettings;
use betterlite_config::tls::Verification;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_prompts::anthropic_invokes::file_blocks::RemoteFileBlocks;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_vertex::vertex_claude_chat::request::prepare as vertex_prepare;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::option_primitives::OptionDefaults;
use betterlite_anthropic::params::DEFAULT_MAX_TOKENS;
use betterlite_anthropic::request::{AnthropicRequest, BillingHeader};
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::decisions::Json;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_capability_predicates::{
    CapabilityEnvironment, CapabilityPredicates as _, CapabilityRequest, NamedCapability,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_vertex::model_policy::capabilities::CapabilityKind;
use betterlite_vertex::model_policy::error::VertexAiError;
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::super::{HandlerCall, ProductionHandlers};

pub(super) async fn prepare(
    client: &ProxiedClient,
    call: &HandlerCall,
    handlers: &ProductionHandlers,
) -> Result<PreparedRequest, VertexAiError> {
    let (cost, source) = (
        handlers.catalogs.model_cost(&call.snapshot),
        handlers.catalogs.current(&call.snapshot),
    );
    let runtime = Runtime::new(&call.snapshot, &cost);
    let mut keys = ModelCostKeys::default();
    let resolution = runtime.resolution();
    let mut capabilities = runtime.capabilities(&mut keys, &resolution);
    let catalogs = CatalogSources {
        patterns: &handlers.patterns,
        runtime: &source,
        packaged: &handlers.catalogs.packaged,
    };
    let fetcher = fetcher(client)?;
    let messages: Vec<Json> = convert(&call.messages)?;
    let downloads = prefetch(&fetcher, &messages).await;
    let media = Files {
        fetcher: &fetcher,
        fetched: &downloads,
    };
    let blocks = RemoteFileBlocks { fetcher: &media };
    let new_id = || Uuid::new_v4().to_string();
    let prompts = PromptDeps {
        fetcher: &media,
        blocks: &blocks,
        new_id: &new_id,
    };
    let defaults = OptionDefaults::default();
    let request = request(call, &defaults)?;
    vertex_prepare(request, &mut capabilities, &catalogs, &prompts)
        .await
        .map_err(|error| VertexAiError {
            status_code: error.status_code().unwrap_or(500),
            message: error.to_string(),
            headers: None,
        })
}

// The tables a capability check reads beside one snapshot, with no configured names, live metadata or HF reads
pub(crate) struct Runtime<'call> {
    snapshot: &'call CatalogSnapshot,
    cost: &'call LiveCostMap,
    provider_catalog: Catalog,
    empty_names: BTreeSet<String>,
    empty_environment: BTreeMap<String, String>,
    hf: HfConfigClient<NoHfConfig>,
}

impl<'call> Runtime<'call> {
    pub(crate) fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.snapshot.catalog,
            known_model_names: &self.empty_names,
            custom_providers: &self.empty_names,
            environment: &self.empty_environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

    pub(crate) fn capabilities<'stack>(
        &'stack self,
        keys: &'stack mut ModelCostKeys,
        resolution: &'stack ResolutionContext<'stack>,
    ) -> CapabilityEnvironment<'stack, NoDynamicMetadata, NoHfConfig> {
        CapabilityEnvironment {
            metadata: MetadataEnvironment {
                model_cost: &self.cost.map.entries,
                vertex: &self.cost.map.vertex,
                generalizations: &self.snapshot.catalog.generalizations,
                resolution,
                normalizers: NameNormalizers {
                    bedrock_base_model: get_bedrock_base_model,
                    bedrock_routing_prefix: strip_bedrock_routing_prefix,
                    mantle_region_split: split_region_prefix,
                },
            },
            keys,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
            provider_catalog: &self.provider_catalog,
            provider_generation: 0,
        }
    }

    pub(crate) fn supports(&self, request: &CapabilityRequest<'_>, kind: CapabilityKind) -> bool {
        self.answer(|capabilities| match kind {
            CapabilityKind::SystemMessages => capabilities
                .supports_factory(request, NamedCapability::SystemMessages.key())
                .now_or_never(),
            CapabilityKind::ResponseSchema => capabilities
                .supports_response_schema(request)
                .now_or_never(),
        })
    }

    // Without live metadata or HF reads the lookup finishes on its first poll.
    pub(crate) fn answer<Ask>(&self, ask: Ask) -> bool
    where
        Ask: FnOnce(&mut CapabilityEnvironment<'_, NoDynamicMetadata, NoHfConfig>) -> Option<bool>,
    {
        let resolution = self.resolution();
        let mut keys = self
            .cost
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut capabilities = self.capabilities(&mut keys, &resolution);
        ask(&mut capabilities).unwrap_or(false)
    }

    pub(crate) fn new(snapshot: &'call CatalogSnapshot, cost: &'call LiveCostMap) -> Self {
        Self {
            snapshot,
            cost,
            provider_catalog: Catalog::new(),
            empty_names: BTreeSet::new(),
            empty_environment: BTreeMap::new(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
        }
    }
}

fn request<'call>(
    call: &'call HandlerCall,
    defaults: &'call OptionDefaults,
) -> Result<AnthropicRequest<'call>, VertexAiError> {
    let messages = serde_json::to_value(&call.messages)
        .and_then(serde_json::from_value)
        .map_err(internal_error)?;
    let mut optional_params: indexmap::IndexMap<String, Json> = convert(&call.optional_params)?;
    optional_params.shift_remove("stream");
    Ok(AnthropicRequest {
        model: &call.model,
        custom_llm_provider: Some("vertex_ai"),
        messages,
        optional_params,
        litellm_params: convert(&call.litellm_params)?,
        headers: AnthropicHeaders {
            values: call.headers.clone().into_iter().collect(),
        },
        defaults,
        catalog: &call.snapshot.catalog,
        default_chat_max_tokens: DEFAULT_MAX_TOKENS,
        billing_header: BillingHeader::Strip,
        modify_params: false,
        global_drop_params: false,
    })
}

fn fetcher(client: &ProxiedClient) -> Result<Fetcher<SystemResolver>, VertexAiError> {
    let urls = UserUrlFetcher {
        validator: UrlValidator::new(SystemResolver, &[], &Verification::Enabled),
        validation: true,
    };
    Fetcher::new(
        client.clone(),
        urls,
        ImageSettings::default().max_download_size_mb,
        Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
        }),
    )
    .map_err(internal_error)
}
