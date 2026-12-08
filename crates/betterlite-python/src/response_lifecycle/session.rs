use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::openai_credentials::{
    Raw as OpenAiCredentialsRaw, Settings as OpenAiCredentialsSettings,
};
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_context::resource_config_selection::responses::ResponsesModelFacts;
use betterlite_core::api::responses_compact_http::service as compact_http;
use betterlite_core::api::responses_compact_http::service::SharedSession as CompactSharedSession;
use betterlite_core::api::responses_lifecycle_call::executor::HttpReadExecutor;
use betterlite_core::api::responses_lifecycle_call::service::ResponsesLifecycle;
use betterlite_core::api::responses_provider_selection::provider_config::{
    ConfigLookup, NativeConfig,
};
use betterlite_core::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_core::api::responses_read_http::config::{
    NoWorkloadIdentity, OpenAiReadConfig, ReadEnvironment,
};
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::service as write_http;
use betterlite_core::api::responses_write_http::service::SharedSession as WriteSharedSession;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service as read_http;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::completion::setup::runtime_config;

use super::convert::SessionWire;
use super::error::SessionError;

pub(crate) type ReadLifecycle<'core> =
    ResponsesLifecycle<HttpReadExecutor<OpenAiReadConfig<NoWorkloadIdentity>, ReadSource<'core>>>;

// Everything one Python lifecycle session owns: the environment snapshot, the clients and the redactor every call reads.
pub(crate) struct LifecycleCore {
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) catalog: Arc<ModelCatalog>,
    pub(crate) known_model_names: BTreeSet<String>,
    pub(crate) custom_providers: BTreeSet<String>,
    pub(crate) registry: JSONProviderRegistry,
    pub(crate) globals: GlobalCredentials,
    pub(crate) openai_key: Option<SecretString>,
    pub(crate) config: Config,
    pub(crate) credentials: OpenAiCredentialsSettings,
    pub(crate) env_api_key: Option<SecretString>,
    pub(crate) env_base_url: Option<String>,
    pub(crate) env_api_base: Option<String>,
    pub(crate) routing: Arc<ProxyPolicy>,
    pub(crate) pool: ClientPool,
    pub(crate) request_timeout: RequestTimeout,
    pub(crate) default_timeout: Duration,
    pub(crate) drop_params: bool,
    pub(crate) redactor: Redactor,
    pub(crate) sink: SilentSink,
}

// The pooled client the read executor asks for; a Python session has no shared aiohttp session.
pub(crate) struct ReadSource<'core>(&'core LifecycleCore);

impl read_http::ClientSource for ReadSource<'_> {
    type Client = ProxiedClient;

    fn client(&self, ssl_verify: Option<bool>) -> Result<ProxiedClient, ClientError> {
        self.0.proxied_client(ssl_verify)
    }
}

impl write_http::ClientSource for LifecycleCore {
    type Client = ProxiedClient;

    fn client(
        &self,
        ssl_verify: Option<bool>,
        _shared_session: Option<WriteSharedSession>,
    ) -> Result<ProxiedClient, ClientError> {
        self.proxied_client(ssl_verify)
    }
}

impl compact_http::ClientSource for LifecycleCore {
    type Client = ProxiedClient;

    fn client(
        &self,
        ssl_verify: Option<bool>,
        _shared_session: Option<CompactSharedSession>,
    ) -> Result<ProxiedClient, ClientError> {
        self.proxied_client(ssl_verify)
    }
}

impl LifecycleCore {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(text: &str) -> Result<Self, SessionError> {
        let mut wire: SessionWire =
            serde_json::from_str(text).map_err(|source| SessionError::Json { source })?;
        let environment = session_environment(wire.environment.take(), wire.openai_key.as_ref());
        let credentials = OpenAiCredentialsRaw::default().convert(&environment)?;
        let env_api_key = environment
            .get("OPENAI_API_KEY")
            .filter(|key| !key.is_empty())
            .map(|key| SecretString::from(key.as_str()));
        let env_base_url = environment
            .get("OPENAI_BASE_URL")
            .filter(|base| !base.is_empty())
            .cloned();
        let env_api_base = environment
            .get("OPENAI_API_BASE")
            .filter(|base| !base.is_empty())
            .cloned();
        let routing = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &environment)?);
        let request_timeout = RequestTimeout::resolve(&environment)?;
        Ok(Self {
            catalog: BundledCatalog::default().get(),
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            globals: GlobalCredentials {
                api_key: secret_text(wire.api_key.as_ref()),
                api_base: wire.api_base.filter(|base| !base.is_empty()),
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
            openai_key: secret_text(wire.openai_key.as_ref()),
            config: runtime_config(),
            credentials,
            env_api_key,
            env_base_url,
            env_api_base,
            routing,
            pool: ClientPool::new(1, TransportLimits::DEFAULT),
            request_timeout,
            default_timeout: Duration::try_from_secs_f64(request_timeout.seconds)
                .unwrap_or_default(),
            drop_params: wire.drop_params,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            sink: SilentSink,
            environment,
        })
    }

    // The module-level credentials a call reads at call time.
    pub(crate) fn globals(&self) -> LiteLlmGlobals {
        LiteLlmGlobals {
            api_base: self.globals.api_base.clone(),
            api_key: self.globals.api_key.clone(),
            openai_key: self.openai_key.clone(),
            organization: self.credentials.organization.clone(),
        }
    }

    pub(crate) fn read_environment(&self) -> ReadEnvironment {
        ReadEnvironment {
            api_key: self.env_api_key.clone(),
            base_url: self.env_base_url.clone(),
            api_base: self.env_api_base.clone(),
        }
    }

    pub(crate) fn write_config(&self) -> OpenAiResponsesConfig<'_> {
        OpenAiResponsesConfig::new(
            &self.credentials,
            self.globals(),
            self.env_api_key.clone(),
            self.globals.api_base.clone(),
        )
    }

    pub(crate) fn read_service(&self) -> Result<ReadLifecycle<'_>, RedactionError> {
        Ok(ResponsesLifecycle {
            executor: HttpReadExecutor {
                config: OpenAiReadConfig::new(
                    self.globals(),
                    self.read_environment(),
                    NoWorkloadIdentity,
                ),
                source: ReadSource(self),
            },
            default_timeout: self.default_timeout,
            facts: ResponsesModelFacts::default(),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        })
    }

    fn resolution_context(&self) -> ResolutionContext<'_> {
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
    fn resolve_with_globals(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let mut resolved = resolve(request, &self.resolution_context())?;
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
        model: Option<&str>,
        call_type: &str,
    ) -> Result<LoggingState, LoggingStateError> {
        let init = LoggingInit {
            model: model.unwrap_or_default().to_owned(),
            call_type: call_type.to_owned(),
            start_time: Utc::now().fixed_offset(),
            litellm_call_id: Uuid::new_v4().to_string(),
            function_id: String::new(),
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

    // The pre-call one lifecycle request logs through; a Python session writes no logs.
    pub(crate) fn pre_post(&self) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.redactor,
            log: &self.sink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: Utc::now().fixed_offset(),
        }
    }

    // The outbound client honours the proxy variables of the environment the session was built from.
    #[cfg_attr(test, mutants::skip)]
    fn proxied_client(&self, ssl_verify: Option<bool>) -> Result<ProxiedClient, ClientError> {
        let tls = TlsPolicy::resolve(&self.config, &self.environment, ssl_verify)?;
        self.pool
            .client(&tls, &self.routing)
            .map_err(ClientError::Pool)
    }
}

impl ModelResolver for LifecycleCore {
    fn resolve_model(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        self.resolve_with_globals(request)
    }
}

impl ConfigLookup for LifecycleCore {
    fn responses_api_config(
        &self,
        _model: &str,
        provider: &str,
        _api_base: Option<&str>,
    ) -> Option<NativeConfig> {
        (provider == "openai").then_some(NativeConfig {
            encrypted_agent_messages: true,
        })
    }
}

// The session logger: a Python call writes no pre- or post-call record.
pub(crate) struct SilentSink;

impl LogSink for SilentSink {
    fn emit(&self, _record: LogRecord) {}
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

// LiteLLM's `value or next`: an empty key counts as unset.
#[cfg_attr(test, mutants::skip)]
fn secret_text(value: Option<&SecretString>) -> Option<SecretString> {
    value
        .filter(|secret| !secret.expose_secret().is_empty())
        .cloned()
}
