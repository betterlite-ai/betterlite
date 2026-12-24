use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::realtime_transport::runtime::SdkRuntime;
use betterlite_config::api::realtime_connect::RealtimeConnectionSettings;
use betterlite_config::api::realtime_http_calls::{
    RealtimeHttpCallSettings, load_settings as load_http_settings,
};
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::realtime_backend_transport::dial::RealtimeWebSocketDialer;
use betterlite_core::api::realtime_connection_plan::vertex::VertexTokenSource;
use betterlite_core::api::realtime_session_logging::queue::RealtimeLogJob;
use betterlite_core::api::realtime_websocket_dialer::WebSocketDialer;
use betterlite_http::aws_duplex::AwsDuplexClient;
use betterlite_http::proxy::ProxiedClient;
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
use betterlite_logging::payload::lifecycle::LoggingLifecycle;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_provider::api::realtime_provider_configs::ProviderRealtimeConfigs;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::Utc;
use indexmap::IndexMap;
use pyo3_async_runtimes::tokio::get_runtime;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::completion::setup::runtime_config;

use super::error::SessionError;
use super::wiring::{self, ChainCredentials, SessionSections};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SessionWire {
    environment: Option<BTreeMap<String, String>>,
    litellm_settings: Option<Json>,
}

// what every call of one session shares: the process environment, the loaded settings, the pooled client and the production realtime pieces
pub(crate) struct RealtimeSession {
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) http_settings: RealtimeHttpCallSettings,
    pub(crate) connection: RealtimeConnectionSettings,
    pub(crate) secrets: LiveSecrets,
    pub(crate) catalog: Arc<ModelCatalog>,
    pub(crate) known_model_names: BTreeSet<String>,
    pub(crate) custom_providers: BTreeSet<String>,
    pub(crate) registry: JSONProviderRegistry,
    pub(crate) client: ProxiedClient,
    pub(crate) verification: Verification,
    pub(crate) dialer: Arc<dyn RealtimeWebSocketDialer>,
    pub(crate) configs: Arc<ProviderRealtimeConfigs>,
    pub(crate) tokens: Arc<VertexTokenSource>,
    pub(crate) lifecycle: Arc<LoggingLifecycle>,
    pub(crate) callbacks: Arc<CallbackRegistry>,
    pub(crate) worker: Arc<LoggingWorker<RealtimeLogJob>>,
    pub(crate) logged_event_types: LoggedEventTypes,
    pub(crate) max_message_size_bytes: usize,
    pub(crate) refresh_enabled: bool,
    pub(crate) bedrock_runtime: SdkRuntime,
    pub(crate) bedrock_credentials: ChainCredentials,
    pub(crate) redactor: Arc<Redactor>,
    pub(crate) sink: SilentSink,
    pub(crate) tasks: TaskTracker,
}

// B247's state for one call, with the correlation the record carries; the package registers no callbacks to hand records to
pub(crate) struct LoggedCall {
    pub(crate) state: LoggingState,
    pub(crate) correlation: CorrelationContext,
}

// the TLS check, the pooled client, the dialer, the catalog, the AWS chain and the configs one session builds over them
struct SessionTransport {
    verification: Verification,
    client: ProxiedClient,
    dialer: Arc<dyn RealtimeWebSocketDialer>,
    catalog: Arc<ModelCatalog>,
    chain: Arc<AwsCredentialChain>,
    configs: Arc<ProviderRealtimeConfigs>,
    tokens: Arc<VertexTokenSource>,
    bedrock_runtime: SdkRuntime,
}

// the redactor, the empty callback registry and the lifecycle one session records through
struct SessionLogging {
    redactor: Arc<Redactor>,
    callbacks: Arc<CallbackRegistry>,
    lifecycle: Arc<LoggingLifecycle>,
}

impl RealtimeSession {
    pub(crate) fn build(settings: &str) -> Result<Self, SessionError> {
        let wire: SessionWire = serde_json::from_str(settings)?;
        let environment = wire.environment.unwrap_or_else(process_environment);
        let document = serde_json::to_string(&BTreeMap::from([(
            "litellm_settings",
            wire.litellm_settings
                .unwrap_or(Json::Object(IndexMap::new())),
        )]))?;
        let http_settings = load_http_settings(&document, environment.clone())
            .map_err(SessionError::HttpSettings)?;
        let sections = SessionSections::load(&document, &environment)?;
        let pieces = transport(&environment, &sections)?;
        let logging = logging_pieces(&sections)?;
        Ok(Self {
            environment,
            http_settings,
            connection: sections.connection,
            secrets: sections.secrets,
            catalog: pieces.catalog,
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            client: pieces.client,
            verification: pieces.verification,
            dialer: pieces.dialer,
            configs: pieces.configs,
            tokens: pieces.tokens,
            lifecycle: logging.lifecycle,
            callbacks: logging.callbacks,
            worker: worker()?,
            logged_event_types: sections.logged_event_types,
            max_message_size_bytes: sections.max_message_size_bytes,
            refresh_enabled: sections.refresh_enabled,
            bedrock_runtime: pieces.bedrock_runtime,
            bedrock_credentials: ChainCredentials(pieces.chain),
            redactor: logging.redactor,
            sink: SilentSink,
            tasks: TaskTracker::new(),
        })
    }

    // B247's logging state for one call, and the correlation B10215's object keeps with it
    pub(crate) fn logging(&self, call_type: &str) -> Result<LoggedCall, LoggingStateError> {
        let init = LoggingInit {
            model: String::new(),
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
        let mut correlation = CorrelationContext::default();
        let state = LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut correlation,
                settings: CorrelationSettings::default(),
            },
            &self.redactor,
            || Uuid::new_v4().to_string(),
            Duration::default,
        )?;
        Ok(LoggedCall { state, correlation })
    }

    // get_llm_provider's context: this session's catalog, environment and registry, and no global credentials of its own
    pub(crate) fn resolution(&self) -> ResolutionContext<'_> {
        let catalog = &self.catalog;
        let known_model_names = &self.known_model_names;
        let custom_providers = &self.custom_providers;
        let environment = &self.environment;
        ResolutionContext {
            catalog,
            known_model_names,
            custom_providers,
            environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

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
}

// the TLS policy, the proxy pool, the dialer, the catalog, the AWS chain and the realtime configs one environment and its sections build
#[cfg_attr(test, mutants::skip)]
fn transport(
    environment: &BTreeMap<String, String>,
    sections: &SessionSections,
) -> Result<SessionTransport, SessionError> {
    let verification = TlsPolicy::resolve(&runtime_config(), environment, None)
        .map_err(SessionError::Tls)?
        .verification;
    let proxy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), environment).map_err(SessionError::Proxy)?,
    );
    let client = ProxiedClient::outbound(&proxy).map_err(SessionError::Client)?;
    let dialer = Arc::new(WebSocketDialer {
        proxy: Arc::clone(&proxy),
    });
    let catalog = BundledCatalog::default().get();
    let secrets = Arc::clone(&sections.secrets.lookup);
    let chain = Arc::new(
        AwsCredentialChain::from_environment(environment.clone(), &client, secrets)
            .map_err(SessionError::AwsCredentials)?,
    );
    let configs = wiring::configs(sections, Arc::clone(&catalog));
    let tokens = wiring::tokens(sections, &client, Arc::clone(&chain));
    let bedrock_runtime = SdkRuntime::new(AwsDuplexClient::from_proxied(&client));
    Ok(SessionTransport {
        verification,
        client,
        dialer,
        catalog,
        chain,
        configs,
        tokens,
        bedrock_runtime,
    })
}

// the redactor, the empty callback registry and the lifecycle one session records through
#[cfg_attr(test, mutants::skip)]
fn logging_pieces(sections: &SessionSections) -> Result<SessionLogging, SessionError> {
    let redactor =
        Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(SessionError::Redact)?);
    let callbacks = Arc::new(CallbackRegistry::new(16));
    let lifecycle = wiring::lifecycle(
        Arc::clone(&redactor),
        Arc::clone(&callbacks),
        sections.base64_limit,
    )?;
    Ok(SessionLogging {
        redactor,
        callbacks,
        lifecycle,
    })
}

// The logging worker needs a running tokio runtime, and one build starts the session's only worker
fn worker() -> Result<Arc<LoggingWorker<RealtimeLogJob>>, SessionError> {
    let runtime = get_runtime();
    let _entered = runtime.enter();
    let worker = LoggingWorker::<RealtimeLogJob>::start(WorkerSettings::default())
        .map_err(SessionError::Worker)?;
    Ok(Arc::new(worker))
}

pub(crate) struct SilentSink;

impl LogSink for SilentSink {
    fn emit(&self, _record: LogRecord) {}
}

mod tests;
