use crate::state::ServerState;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_config::sections::prompt_cache_accounting::Settings as CacheSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_embedding_dispatch::Settings as VertexEmbeddingSettings;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_core::vertex_embedding_dispatch::{Pinned, pin};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_provider::anthropic_dispatch::gateway::runtime::{CapabilityCatalogs, LiveCostMap};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::AnthropicMessagesHost;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, GoogleAuth};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::GatewaySetupError;
use super::cache::GatewayCache;
// the wall clock one gateway reads, injected so a test can pin the logging start time
pub(crate) type Clock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;

pub(super) struct GatewayHosts {
    model_cost: Arc<CatalogStore>,
    catalogs: Arc<CapabilityCatalogs>,
    current: CatalogDerived<GatewayHost>,
    patterns: Arc<CandidatePatterns>,
    known_model_names: BTreeSet<String>,
    client: ProxiedClient,
    redactor: Arc<Redactor>,
    budgets: Budgets,
    environment: BTreeMap<String, String>,
    startup: CacheSettings,
    overrides: Arc<RuntimeOverrides>,
    hosts: HostSettings,
    secrets: LiveSecrets,
    use_bearer_for_custom_base: bool,
    clock: Clock,
    vertex: VertexSettings,
    vertex_google: Arc<GoogleAuth>,
    vertex_credential_clock: Arc<dyn CredentialClock>,
    vertex_embedding: VertexEmbeddingSettings,
    bindings: ModelBindings,
    aws: Arc<AwsCredentialChain>,
    subscription: Arc<SubscriptionRuntime>,
}

impl GatewayHosts {
    // All stages of one dispatch keep this host, even if a reload races an upstream call.
    pub(super) fn current(&self) -> Arc<GatewayHost> {
        let snapshot = self.model_cost.load();
        self.current.get(&snapshot, |_loaded, _previous| {
            let cost = self.catalogs.model_cost(&snapshot);
            let anthropic = self.provider(&snapshot, &cost);
            GatewayHost {
                cache: GatewayCache {
                    startup: self.startup,
                    overrides: Arc::clone(&self.overrides),
                    environment: self.environment.clone(),
                    cost,
                },
                anthropic,
                hosts: self.hosts.clone(),
                secrets: self.secrets.clone(),
                use_bearer_for_custom_base: self.use_bearer_for_custom_base,
                clock: Arc::clone(&self.clock),
                vertex: self.vertex.clone(),
                vertex_google: Arc::clone(&self.vertex_google),
                vertex_credential_clock: Arc::clone(&self.vertex_credential_clock),
                vertex_embedding: self.vertex_embedding.clone(),
                vertex_pinned: self.bindings.pinned.clone(),
                vertex_models: self.bindings.models.clone(),
                aws: Arc::clone(&self.aws),
                subscription: Arc::clone(&self.subscription),
            }
        })
    }

    fn provider(
        &self,
        snapshot: &Arc<CatalogSnapshot>,
        cost: &LiveCostMap,
    ) -> AnthropicMessagesHost {
        let source = self.catalogs.current(snapshot);
        AnthropicMessagesHost {
            client: self.client.clone(),
            redactor: Redactor::clone(&self.redactor),
            catalog: Arc::clone(&snapshot.catalog),
            map: Arc::clone(&cost.map),
            source,
            packaged: Arc::clone(&self.catalogs.packaged),
            patterns: Arc::clone(&self.patterns),
            provider_catalog: Catalog::new(),
            environment: self.environment.clone(),
            known_model_names: self.known_model_names.clone(),
            custom_providers: BTreeSet::new(),
            credentials: GlobalCredentials::default(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            budgets: self.budgets,
        }
    }
}

pub(super) struct GatewayHost {
    pub(super) cache: GatewayCache,
    pub(super) anthropic: AnthropicMessagesHost,
    pub(super) hosts: HostSettings,
    pub(super) secrets: LiveSecrets,
    pub(super) use_bearer_for_custom_base: bool,
    pub(super) clock: Clock,
    pub(super) vertex: VertexSettings,
    pub(super) vertex_google: Arc<GoogleAuth>,
    pub(super) vertex_credential_clock: Arc<dyn CredentialClock>,
    pub(super) vertex_embedding: VertexEmbeddingSettings,
    pub(super) vertex_pinned: BTreeMap<String, Pinned>,
    pub(super) vertex_models: BTreeMap<String, String>,
    pub(super) aws: Arc<AwsCredentialChain>,
    pub(super) subscription: Arc<SubscriptionRuntime>,
}

// rows is the routing router's config: the pinned Vertex credentials come from its model_list, never config.yaml's
pub(super) fn build(
    state: &ServerState,
    rows: &Config,
    clock: Clock,
    vertex_google: GoogleAuth,
    vertex_credential_clock: Arc<dyn CredentialClock>,
) -> Result<GatewayHosts, GatewaySetupError> {
    let sections = &state.config.sections;
    let bindings = pinned_models(rows)?;
    let patterns = CandidatePatterns::new().map_err(GatewaySetupError::Patterns)?;
    let known_model_names = rows
        .model_list
        .iter()
        .map(|deployment| deployment.model_name.clone())
        .collect();
    Ok(GatewayHosts {
        model_cost: Arc::clone(&state.shared.model_cost),
        catalogs: Arc::clone(&state.shared.anthropic_catalogs),
        current: CatalogDerived::default(),
        patterns: Arc::new(patterns),
        known_model_names,
        client: state.executor.client.clone(),
        redactor: Arc::clone(&state.redactor),
        budgets: sections.anthropic_capability_catalog,
        environment: state.shared.environment.clone(),
        startup: sections.prompt_cache_accounting,
        overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
        hosts: sections.native_messages_hosts_settings.clone(),
        secrets: state.shared.live_secrets.clone(),
        use_bearer_for_custom_base: sections.anthropic_credentials.use_bearer_for_custom_base,
        clock,
        vertex: sections.vertex_credential_sources.clone(),
        vertex_google: Arc::new(vertex_google),
        vertex_credential_clock,
        vertex_embedding: sections.vertex_embedding_dispatch.clone(),
        bindings,
        aws: Arc::new(state.shared.aws_credentials.clone()),
        subscription: Arc::clone(&state.subscription_runtime),
    })
}

pub(super) fn resolution(host: &AnthropicMessagesHost) -> ResolutionContext<'_> {
    ResolutionContext {
        catalog: &host.catalog,
        known_model_names: &host.known_model_names,
        custom_providers: &host.custom_providers,
        environment: &host.environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: host.credentials.clone(),
    }
}
pub(super) fn capabilities<'stack>(
    host: &'stack AnthropicMessagesHost,
    keys: &'stack mut ModelCostKeys,
    resolution: &'stack ResolutionContext<'stack>,
) -> CapabilityEnvironment<'stack, NoDynamicMetadata, NoHfConfig> {
    CapabilityEnvironment {
        metadata: MetadataEnvironment {
            model_cost: &host.map.entries,
            vertex: &host.map.vertex,
            generalizations: &host.catalog.generalizations,
            resolution,
            normalizers: NameNormalizers {
                bedrock_base_model: get_bedrock_base_model,
                bedrock_routing_prefix: strip_bedrock_routing_prefix,
                mantle_region_split: split_region_prefix,
            },
        },
        keys,
        dynamic: &NoDynamicMetadata,
        hf: &host.hf,
        provider_catalog: &host.provider_catalog,
        provider_generation: 0_u64,
    }
}

pub(super) fn logging_state(
    redactor: &Redactor,
    start_time: DateTime<FixedOffset>,
) -> Result<LoggingState, GatewaySetupError> {
    LoggingState::new(
        LoggingInit {
            model: "messages-host".to_owned(),
            call_type: "anthropic_messages".to_owned(),
            start_time,
            litellm_call_id: "messages-host".to_owned(),
            function_id: "messages-host".to_owned(),
            messages: None,
            stream: None,
            litellm_trace_id: None,
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        },
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        redactor,
        || "messages-host".to_owned(),
        Duration::default,
    )
    .map_err(GatewaySetupError::Logging)
}

fn pinned_models(config: &Config) -> Result<ModelBindings, GatewaySetupError> {
    let vertex_embedding = &config.sections.vertex_embedding_dispatch;
    let mut vertex_pinned = BTreeMap::new();
    let mut vertex_models = BTreeMap::new();
    for (deployment, settings) in config.model_list.iter().zip(&vertex_embedding.deployments) {
        let Some(full_model) = deployment.litellm_params.model.as_deref() else {
            continue;
        };
        let Some(model) = full_model.strip_prefix("vertex_ai/") else {
            continue;
        };
        let pinned = pin(&settings.0).map_err(GatewaySetupError::VertexDispatch)?;
        vertex_pinned.insert(deployment.model_name.clone(), pinned.clone());
        vertex_pinned.insert(full_model.to_owned(), pinned.clone());
        vertex_pinned.insert(model.to_owned(), pinned);
        vertex_models.insert(deployment.model_name.clone(), model.to_owned());
    }
    Ok(ModelBindings {
        pinned: vertex_pinned,
        models: vertex_models,
    })
}

struct ModelBindings {
    pinned: BTreeMap<String, Pinned>,
    models: BTreeMap<String, String>,
}
