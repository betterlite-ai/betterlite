use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::{ConfigLoader, startup::process_environment};
use betterlite_config::sections::openai_workload_identity;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::mock::chat::response as mock_chat;
use betterlite_core::mock::embedding::response as mock_embedding;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::OpenAiDefaults;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::mcp_loop::responses_ports::ResponsesMcpPorts;
use chrono::Utc;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use uuid::Uuid;

use crate::completion::setup::{mcp_transports, openai_defaults, outbound_client};
use crate::vector_search::{RagSearcher, SessionCore, SystemClock, SystemIds};

use super::convert::SessionWire;
use super::error::SessionError;
// Everything one Python responses session owns: the environment snapshot, the clients and the ports every call reads.
pub(crate) struct SessionState {
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) catalog: Arc<ModelCatalog>,
    pub(crate) known_model_names: BTreeSet<String>,
    pub(crate) custom_providers: BTreeSet<String>,
    pub(crate) registry: JSONProviderRegistry,
    pub(crate) client: ProxiedClient,
    pub(crate) subscription: SubscriptionRuntime,
    pub(crate) defaults: OpenAiDefaults,
    pub(crate) openai_identity: openai_workload_identity::Settings,
    pub(crate) default_max_retries: i64,
    pub(crate) redactor: Redactor,
    pub(crate) globals: GlobalCredentials,
    pub(crate) drop_params: bool,
    pub(crate) reasoning_auto_summary: bool,
    pub(crate) executor: ChatExecutor,
    pub(crate) mcp: ResponsesMcpPorts,
    pub(crate) searches: RagSearcher,
    pub(crate) tool_calls: Arc<DualLocalCache>,
}
// The vector store session's own settings text, so both families resolve the same module credentials.
#[derive(Serialize)]
struct SearchSession<'wire> {
    environment: &'wire BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<&'wire str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_base: Option<&'wire str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    openai_key: Option<&'wire str>,
}

impl SessionState {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(text: &str, tool_calls: Arc<DualLocalCache>) -> Result<Self, SessionError> {
        let mut wire: SessionWire =
            serde_json::from_str(text).map_err(|source| SessionError::Json { source })?;
        let pinned = wire.environment.take();
        let environment = session_environment(pinned, wire.openai_key.as_ref());
        let (client, catalog, executor) = session_executor(&environment)?;
        let lookup = environment.clone();
        let config = ConfigLoader { lookup }.load("{}")?;
        let subscription =
            SubscriptionRuntime::new(&config, &client, Arc::clone(&executor.model_cost));
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
        let credentials = session_credentials(
            secret_text(wire.api_key.as_ref()),
            wire.api_base.filter(|base| !base.is_empty()),
        );
        let transports = mcp_transports(&environment)?;
        let mcp = ResponsesMcpPorts::new(wire.mcp_servers, &transports, || Utc::now().timestamp())?;
        let searches = session_searches(
            &environment,
            credentials.api_key.as_ref(),
            credentials.api_base.as_deref(),
            wire.openai_key.as_ref(),
        )?;
        Ok(Self {
            defaults: openai_defaults(&environment),
            openai_identity: config.sections.openai_workload_identity,
            default_max_retries: config.sections.azure_endpoints.default_max_retries,
            environment,
            catalog,
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            client,
            subscription,
            redactor,
            globals: credentials.globals,
            drop_params: wire.drop_params,
            reasoning_auto_summary: wire.reasoning_auto_summary,
            executor,
            mcp,
            searches,
            tool_calls,
        })
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn context(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        }
    }

    // LiteLLM's OpenAI branch reads litellm.api_key and litellm.api_base after the call's own values.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn resolve(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let mut resolved = resolve(request, &self.context())?;
        if matches!(
            resolved.provider,
            ProviderIdentity::Known(ProviderId::Openai)
        ) {
            if request.api_key.is_none() && resolved.api_key.is_none() {
                resolved.api_key.clone_from(&self.globals.api_key);
            }
            if request.api_base.is_none() && resolved.api_base.is_none() {
                resolved.api_base.clone_from(&self.globals.api_base);
            }
        }
        Ok(resolved)
    }

    // The Pre Call logging a Python session starts from where the SDK's decorator would have built it.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn logging(
        &self,
        model: &str,
        call_type: &str,
        stream: Option<bool>,
    ) -> Result<LoggingState, LoggingStateError> {
        let init = LoggingInit {
            model: model.to_owned(),
            call_type: call_type.to_owned(),
            start_time: Utc::now().fixed_offset(),
            litellm_call_id: Uuid::new_v4().to_string(),
            function_id: String::new(),
            messages: None,
            stream,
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
        };
        LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut CorrelationContext::default(),
                settings: CorrelationSettings::default(),
            },
            &self.redactor,
            || Uuid::new_v4().to_string(),
            || Duration::ZERO,
        )
    }
}

struct Credentials {
    api_key: Option<SecretString>,
    api_base: Option<String>,
    globals: GlobalCredentials,
}

#[cfg_attr(test, mutants::skip)]
fn session_environment(
    pinned: Option<BTreeMap<String, String>>,
    openai_key: Option<&SecretString>,
) -> BTreeMap<String, String> {
    let mut environment = pinned.unwrap_or_else(process_environment);
    if let Some(key) = secret_text(openai_key) {
        environment.insert(
            String::from("OPENAI_API_KEY"),
            key.expose_secret().to_owned(),
        );
    }
    environment
}

#[cfg_attr(test, mutants::skip)]
fn session_credentials(api_key: Option<SecretString>, api_base: Option<String>) -> Credentials {
    let globals = GlobalCredentials {
        api_key: api_key.clone(),
        api_base: api_base.clone(),
        xai_key: None,
        inception_key: None,
        lemonade_key: None,
    };
    Credentials {
        api_key,
        api_base,
        globals,
    }
}

#[cfg_attr(test, mutants::skip)]
fn session_executor(
    environment: &BTreeMap<String, String>,
) -> Result<(ProxiedClient, Arc<ModelCatalog>, ChatExecutor), SessionError> {
    let client = outbound_client(environment)?;
    let model_cost = Arc::new(CatalogStore::bundled());
    let catalog = Arc::clone(&model_cost.load().catalog);
    let completion = CompletionCatalog::new(&catalog);
    let capabilities = CatalogCapabilities {
        chat_models: completion.chat_models,
        text_models: completion.text_models,
    };
    let executor = ChatExecutor {
        vertex_dispatch_settings: VertexDispatchSettings::default(),
        vertex_chat: None,
        client: client.clone(),
        deployments: Vec::new(),
        catalog: capabilities,
        random: Mutex::new(StdRng::seed_from_u64(0_u64)),
        clock: || 0_u64,
        next_id: Uuid::new_v4,
        mock: MockSettings::default(),
        mock_chat,
        mock_embedding,
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        model_cost,
    };
    Ok((client, catalog, executor))
}

// The vector search session reads the same module credentials as the responses call.
#[cfg_attr(test, mutants::skip)]
fn session_searches(
    environment: &BTreeMap<String, String>,
    api_key: Option<&SecretString>,
    api_base: Option<&str>,
    openai_key: Option<&SecretString>,
) -> Result<RagSearcher, SessionError> {
    let search_text = serde_json::to_string(&SearchSession {
        environment,
        api_key: api_key.map(ExposeSecret::expose_secret),
        api_base,
        openai_key: openai_key.map(ExposeSecret::expose_secret),
    })
    .map_err(|source| SessionError::Json { source })?;
    Ok(RagSearcher {
        core: SessionCore::build(
            &search_text,
            Arc::new(SystemClock::new()),
            Arc::new(SystemIds),
        )?,
    })
}

// LiteLLM's `value or next`: an empty key counts as unset.
#[cfg_attr(test, mutants::skip)]
fn secret_text(value: Option<&SecretString>) -> Option<SecretString> {
    value
        .filter(|secret| !secret.expose_secret().is_empty())
        .cloned()
}
