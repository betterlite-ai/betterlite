use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use chrono::Utc;
use indexmap::IndexMap;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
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
use secrecy::{ExposeSecret as _, SecretString};

// One messages host and the B8580 settings its four JSON-native arms read.
pub(super) struct GatewayHost {
    pub(super) anthropic: AnthropicMessagesHost,
    pub(super) hosts: HostSettings,
    pub(super) eden: EdenAiEnv,
}

// The host is built once per route from the same inputs the Python session's MessagesCore::build reads.
pub(super) fn build(
    config: &Config,
    client: ProxiedClient,
    catalog: Arc<ModelCatalog>,
) -> Result<GatewayHost, String> {
    let bytes = (BundledCatalog::default().asset)().map_err(|error| error.to_string())?;
    let map = ModelCostMap::parse(&bytes).map_err(|error| error.to_string())?;
    let source = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    let patterns = CandidatePatterns::new().map_err(|error| error.to_string())?;
    let environment = environment(config);
    let credentials = &config.sections.anthropic_credentials;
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
            settings: AnthropicSettings {
                api_key: credentials.api_key.clone(),
                auth_token: credentials.auth_token.clone(),
                api_base: credentials.api_base.clone(),
                use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
                anthropic_version: AnthropicSettings::default().anthropic_version,
            },
            client,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                .map_err(|error| error.to_string())?,
            catalog,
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
            budgets: config.sections.anthropic_capability_catalog,
        },
        hosts,
        eden,
    })
}

// The snapshot the config loader kept: a name it resolved to a value, an unset name left out.
pub(super) fn environment(config: &Config) -> BTreeMap<String, String> {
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

// B10247 keeps these two builders pub(crate); the route rebuilds them from the host's public fields.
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

// The capability stack B8580's thinking transform and the chat adapter ask their questions through.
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

// Eden's transform_response logs the cost its reply reports, so the call needs one logging state.
pub(super) fn logging_state(redactor: &Redactor) -> Result<LoggingState, String> {
    LoggingState::new(
        LoggingInit {
            model: "messages-host".to_owned(),
            call_type: "anthropic_messages".to_owned(),
            start_time: Utc::now().fixed_offset(),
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
    .map_err(|error| error.to_string())
}
