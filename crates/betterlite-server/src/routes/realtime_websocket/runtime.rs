use std::sync::Arc;

use betterlite_bedrock::realtime_transport::runtime::SdkRuntime;
use betterlite_config::api::realtime_connect::{RealtimeConnectionSettings, settings_from_config};
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::loader::ConfigError;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError, Verification};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_backend_transport::dial::RealtimeWebSocketDialer;
use betterlite_core::api::realtime_connection_plan::vertex::VertexTokenSource;
use betterlite_core::api::realtime_websocket_dialer::WebSocketDialer;
use betterlite_env::EnvError;
use betterlite_http::aws_duplex::AwsDuplexClient;
use betterlite_logging::logging_failure::deployment::DeploymentFailureListener;
use betterlite_logging::payload::lifecycle::LoggingLifecycle;
use betterlite_provider::api::realtime_provider_configs::{
    ProviderRealtimeConfigs, ProviderRealtimeSettings,
};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use thiserror::Error;

use crate::routes::callback_replay::build::{StateError, server_lifecycle};
use crate::routes::realtime::transport::Transport;
use crate::routing::cooldown_policy::listener::RouterFailures;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub(super) enum RuntimeError {
    #[error("the realtime redactor could not be built: {0}")]
    Redaction(#[source] RedactionError),
    #[error("the realtime proxy settings could not be read: {0}")]
    Proxy(#[source] EnvError),
    #[error("the realtime connection settings could not be read: {0}")]
    Connection(#[source] ConfigError),
    #[error("the realtime TLS policy could not be resolved: {0}")]
    Tls(#[source] TlsPolicyError),
    #[error("the realtime logging lifecycle could not be built: {0}")]
    Lifecycle(#[source] StateError),
}

// what every session shares: the resolution state, B1011's globals, B10214's configs and tokens, the dialer, the lifecycle and Bedrock's runtime
pub(super) struct SessionRuntime {
    pub(super) transport: Transport,
    pub(super) connection: RealtimeConnectionSettings,
    pub(super) configs: Arc<ProviderRealtimeConfigs>,
    pub(super) tokens: Arc<VertexTokenSource>,
    pub(super) dialer: Arc<dyn RealtimeWebSocketDialer>,
    pub(super) verification: Verification,
    pub(super) lifecycle: Arc<LoggingLifecycle>,
    pub(super) redactor: Arc<Redactor>,
    pub(super) bedrock_runtime: SdkRuntime,
    pub(super) logged_event_types: LoggedEventTypes,
    pub(super) max_message_size_bytes: usize,
    pub(super) refresh_enabled: bool,
}

impl SessionRuntime {
    // the oracle cases reach this server wiring; no in-scope unit test does
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn build(state: &Arc<ServerState>) -> Result<Self, RuntimeError> {
        let config = &state.config;
        let sections = &config.sections;
        let environment = &state.shared.environment;
        let redactor =
            Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(RuntimeError::Redaction)?);
        let proxy = ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, environment)
            .map_err(RuntimeError::Proxy)?;
        let timeout = config
            .litellm_settings
            .request_timeout
            .unwrap_or(RequestTimeout::DEFAULT_SECONDS);
        let tls = TlsPolicy::resolve(config, environment, None).map_err(RuntimeError::Tls)?;
        let lifecycle = session_lifecycle(state, &redactor)?;
        Ok(Self {
            transport: Transport::build(state, timeout),
            connection: settings_from_config(config, environment)
                .map_err(RuntimeError::Connection)?,
            configs: provider_configs(state),
            tokens: Arc::new(vertex_credential_cache(state)),
            dialer: Arc::new(WebSocketDialer {
                proxy: Arc::new(proxy),
            }),
            verification: tls.verification,
            lifecycle,
            bedrock_runtime: SdkRuntime::new(AwsDuplexClient::from_proxied(&state.shared.client)),
            logged_event_types: (*sections.realtime_session_state.logged_real_time_event_types)
                .clone(),
            max_message_size_bytes: sections.openai_realtime.max_message_size_bytes,
            refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
            redactor,
        })
    }
}

// B10214's Gemini, Vertex Live, Chirp and Meta configs over the live cost map and the config's provider sections
fn provider_configs(state: &ServerState) -> Arc<ProviderRealtimeConfigs> {
    let config = &state.config;
    let sections = &config.sections;
    Arc::new(ProviderRealtimeConfigs::new(ProviderRealtimeSettings {
        catalog: Arc::clone(&state.shared.model_cost.load().catalog),
        limits: ApiLimits::default(),
        studio: sections.studio_identity.clone(),
        vertex: sections.vertex_credential_sources.clone(),
        schema: sections.vertex_schema_shaping.clone(),
        defer_setup: config.litellm_settings.gemini_live_defer_setup,
    }))
}

// B10215's lifecycle with B10404's RouterFailures, so a failed session cools its deployment; no routing runtime, no listener
fn session_lifecycle(
    state: &ServerState,
    redactor: &Arc<Redactor>,
) -> Result<Arc<LoggingLifecycle>, RuntimeError> {
    let mut listeners: Vec<Arc<dyn DeploymentFailureListener>> = Vec::new();
    if let Some(failures) = RouterFailures::of_server(state) {
        listeners.push(Arc::new(failures));
    }
    let registry = Arc::clone(&state.shared.callbacks);
    server_lifecycle(&state.config, registry, redactor, listeners).map_err(RuntimeError::Lifecycle)
}
