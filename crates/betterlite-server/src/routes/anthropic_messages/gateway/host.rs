use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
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
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::AnthropicMessagesHost;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::SecretString;

use super::GatewaySetupError;
// the wall clock one gateway reads, injected so a test can pin the logging start time
pub(crate) type Clock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;
pub(super) struct GatewayHost {
    pub(super) anthropic: AnthropicMessagesHost,
    pub(super) hosts: HostSettings,
    pub(super) eden: EdenAiEnv,
    pub(super) clock: Clock,
}

pub(super) fn build(
    config: &Config,
    client: ProxiedClient,
    catalog: Arc<ModelCatalog>,
    environment: &BTreeMap<String, String>,
    clock: Clock,
) -> Result<GatewayHost, GatewaySetupError> {
    let bytes = (BundledCatalog::default().asset)().map_err(GatewaySetupError::Asset)?;
    let map = ModelCostMap::parse(&bytes).map_err(GatewaySetupError::CostMap)?;
    let source = serde_json::from_slice(&bytes).map_err(GatewaySetupError::CatalogJson)?;
    let patterns = CandidatePatterns::new().map_err(GatewaySetupError::Patterns)?;
    let hosts = config.sections.native_messages_hosts_settings.clone();
    let eden = EdenAiEnv {
        api_key: environment
            .get("EDENAI_API_KEY")
            .map(|value| SecretString::from(value.clone())),
        api_base: environment.get("EDENAI_API_BASE").cloned(),
        global_api_key: hosts.global_api_key.clone(),
    };
    Ok(GatewayHost {
        anthropic: AnthropicMessagesHost {
            settings: anthropic_settings(config),
            client,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                .map_err(GatewaySetupError::Redactor)?,
            catalog,
            map,
            source,
            patterns,
            provider_catalog: Catalog::new(),
            environment: environment.clone(),
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect::<BTreeSet<_>>(),
            custom_providers: BTreeSet::new(),
            credentials: GlobalCredentials::default(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            budgets: config.sections.anthropic_capability_catalog,
        },
        hosts,
        eden,
        clock,
    })
}
fn anthropic_settings(config: &Config) -> AnthropicSettings {
    let credentials = &config.sections.anthropic_credentials;
    AnthropicSettings {
        api_key: credentials.api_key.clone(),
        auth_token: credentials.auth_token.clone(),
        api_base: credentials.api_base.clone(),
        use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
        anthropic_version: AnthropicSettings::default().anthropic_version,
    }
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
