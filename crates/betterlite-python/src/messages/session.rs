use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::anthropic_credentials::Settings as CredentialSettings;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_call::seams::{McpExpansion, MessagesNativeCallSeams};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ProviderLookup, ProviderResolution, ResolvedTarget,
};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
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
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve as route_model};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use secrecy::SecretString;

use super::convert::{
    FailureContext, MessagesAnswer, MessagesFailure, SessionWire, answer_of, dispatch_input,
    lend_credentials,
};
use super::error::SessionError;

// The provider B1134 routes every Claude model to, and the provider the beta header rules name.
pub(super) const ANTHROPIC: &str = "anthropic";

// One Python messages session: the client, catalogs and credentials every call of it runs with.
pub(crate) struct MessagesCore {
    pub(super) settings: AnthropicSettings,
    pub(super) client: ProxiedClient,
    pub(super) redactor: Redactor,
    pub(super) catalog: Arc<ModelCatalog>,
    pub(super) map: ModelCostMap,
    pub(super) source: RawCatalog,
    pub(super) patterns: CandidatePatterns,
    pub(super) provider_catalog: Catalog,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) known_model_names: BTreeSet<String>,
    pub(super) custom_providers: BTreeSet<String>,
    pub(super) credentials: GlobalCredentials,
    pub(super) hf: HfConfigClient<NoHfConfig>,
    pub(super) budgets: Budgets,
    // the key the session settings name, lent to a call whose payload carries none
    api_key: Option<SecretString>,
}

impl MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(settings: &str) -> Result<Self, SessionError> {
        let wire: SessionWire = serde_json::from_str(settings)?;
        let environment = wire.environment.unwrap_or_else(process_environment);
        let client = crate::completion::setup::outbound_client(&environment)?;
        let credentials = CredentialSettings::resolve_environment(&environment)?;
        let bytes = (BundledCatalog::default().asset)()?;
        let map = ModelCostMap::parse(&bytes)?;
        let source = serde_json::from_slice(&bytes).map_err(SessionError::CatalogJson)?;
        let patterns = CandidatePatterns::new()?;
        let api_key = wire.api_key.map(SecretString::from);
        Ok(Self {
            settings: anthropic_settings(credentials),
            client,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            catalog: BundledCatalog::default().get(),
            map,
            source,
            patterns,
            provider_catalog: Catalog::new(),
            environment,
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            credentials: GlobalCredentials::default(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            budgets: Budgets::default(),
            api_key,
        })
    }

    // anthropic_messages_handler: B1134's dispatcher answer, or the exception class it maps to.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn messages(&self, text: &str) -> Result<MessagesAnswer, MessagesFailure> {
        let mut input = dispatch_input(text).map_err(|error| {
            MessagesFailure::plain(format!(
                "the call payload is not a messages request: {error}"
            ))
        })?;
        lend_credentials(&mut input, self.api_key.as_ref());
        let model = input
            .request
            .as_ref()
            .map_or("", |request| request.model.as_str());
        let context = FailureContext {
            model,
            provider: Some(ANTHROPIC),
            redactor: &self.redactor,
        };
        match self.dispatch(&input).await {
            Ok(outcome) => answer_of(outcome),
            Err(failure) => Err(context.dispatch(&failure)),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn dispatch(
        &self,
        input: &MessagesDispatchInput,
    ) -> Result<MessagesNativeCallResult, MessagesDispatchError> {
        let catalogs = CatalogSources {
            patterns: &self.patterns,
            runtime: &self.source,
            packaged: &self.source,
        };
        let resolution = MessagesResolution { core: self };
        let bridge = NoBridge;
        let cache = IdentityCache;
        let mcp = NoMcp;
        let selector = AnthropicSelector;
        let seams = MessagesNativeCallSeams {
            selector: &selector,
            provider: &resolution,
            bridge: &bridge,
            cache: &cache,
            mcp: &mcp,
            catalogs: &catalogs,
        };
        MessagesPublicDispatch { native: &seams }
            .dispatch(input, self)
            .await
            .map(|dispatched| dispatched.outcome)
    }

    // The capability stack B1134's request transform asks its questions through.
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn capabilities<'stack>(
        &'stack self,
        keys: &'stack mut ModelCostKeys,
        resolution: &'stack ResolutionContext<'stack>,
        catalogs: &'stack CatalogSources<'stack>,
    ) -> CapabilityEnvironment<'stack, NoDynamicMetadata, NoHfConfig> {
        CapabilityEnvironment {
            metadata: MetadataEnvironment {
                model_cost: &self.map.entries,
                vertex: &self.map.vertex,
                generalizations: &self.catalog.generalizations,
                resolution,
                normalizers: NameNormalizers {
                    bedrock_base_model: betterlite_context::bedrock_model::get_bedrock_base_model,
                    bedrock_routing_prefix:
                        betterlite_context::bedrock_model::strip_bedrock_routing_prefix,
                    mantle_region_split:
                        betterlite_bedrock::mantle_inputs::region::split_region_prefix,
                },
            },
            keys,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
            provider_catalog: &self.provider_catalog,
            provider_generation: 0_u64,
        }
    }

    // The resolver's borrowed inputs, rebuilt for every call.
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: self.credentials.clone(),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn anthropic_settings(credentials: CredentialSettings) -> AnthropicSettings {
    AnthropicSettings {
        api_key: credentials.api_key,
        auth_token: credentials.auth_token,
        api_base: credentials.api_base,
        use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
        anthropic_version: AnthropicSettings::default().anthropic_version,
    }
}

// get_llm_provider through betterlite's resolver; a model it cannot route is the dispatcher's 400.
struct MessagesResolution<'core> {
    core: &'core MessagesCore,
}

impl ProviderResolution for MessagesResolution<'_> {
    #[cfg_attr(test, mutants::skip)]
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        let api_key = lookup
            .api_key
            .map(|text| SecretString::from(text.to_owned()));
        let request = ResolutionRequest {
            model: lookup.model?,
            custom_llm_provider: lookup.custom_llm_provider,
            api_base: lookup.api_base,
            api_key: api_key.as_ref(),
        };
        let context = self.core.resolution();
        let resolved = route_model(&request, &context).ok()?;
        Some(ResolvedTarget {
            model: resolved.model,
            provider: resolved.provider.slug().to_owned(),
            api_base: resolved.api_base,
        })
    }
}

// B4126 owns the cache-control injection; until it lands this hook hands the request back unchanged.
struct IdentityCache;

impl CacheControlHook for IdentityCache {
    #[cfg_attr(test, mutants::skip)]
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        Ok(CacheControlOutcome {
            messages: request.messages.to_vec(),
            system: request.system.cloned(),
        })
    }
}

// No deployment opts into the Responses bridge in a Python session, so its policy answers no mode.
struct NoBridge;

impl BridgePolicy for NoBridge {
    #[cfg_attr(test, mutants::skip)]
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Ok(BridgeOutcome {
            mode: None,
            model: request.model.to_owned(),
        })
    }
}

// The litellm_proxy MCP gateway expands nothing.
struct NoMcp;

impl McpExpansion for NoMcp {
    #[cfg_attr(test, mutants::skip)]
    fn expands(&self, _tools: &[Json]) -> bool {
        false
    }
}

struct AnthropicSelector;

impl MessagesConfigSelector<()> for AnthropicSelector {
    #[cfg_attr(test, mutants::skip)]
    fn select(&self, provider: &str, _model: &str) -> Option<()> {
        (provider == ANTHROPIC).then_some(())
    }
}
