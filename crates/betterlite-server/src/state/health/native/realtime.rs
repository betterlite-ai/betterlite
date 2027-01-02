use std::sync::Arc;

use betterlite_config::api::realtime_connect::{
    AZURE_PROTOCOL_VARIABLE, CREDENTIAL_TIMEOUT_VARIABLE, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_connection_plan::RealtimeProbeSettings;
use betterlite_core::api::realtime_websocket_dialer::WebSocketDialer;
use betterlite_env::number;
use betterlite_foundry::chat::sources::NoSources;
use betterlite_models::catalog::ModelCatalog;
use betterlite_provider::api::realtime_provider_configs::{
    ProviderRealtimeConfigs, ProviderRealtimeSettings,
};
use betterlite_provider::api::realtime_websocket_session::dispatch::ProviderRealtimeDispatch;
use betterlite_server_ops::health_native_backend::realtime_probe::{
    RealtimeProbe, VertexLiveProbe,
};
use betterlite_vertex::token_cache::CredentialCache;

use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::{ServerState, request_setup::snapshot};

use super::BuildError;

pub(super) fn build(
    server: &ServerState,
    catalog: &Arc<ModelCatalog>,
) -> Result<RealtimeProbe, BuildError> {
    let shared = &server.shared;
    let sections = &server.config.sections;
    let tokens = Arc::new(vertex_credential_cache(server));
    let vertex = VertexLiveProbe {
        catalog: Arc::clone(catalog),
        settings: sections.vertex_credential_sources.clone(),
        tokens: Arc::<CredentialCache>::clone(&tokens),
    };
    let configs = ProviderRealtimeConfigs::new(ProviderRealtimeSettings {
        catalog: Arc::clone(catalog),
        limits: ApiLimits::default(),
        studio: sections.studio_identity.clone(),
        vertex: sections.vertex_credential_sources.clone(),
        schema: sections.vertex_schema_shaping.clone(),
        defer_setup: server.config.litellm_settings.gemini_live_defer_setup,
    });
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::new(configs),
        tokens,
        sources: NoSources,
        environment: shared.environment.clone(),
        refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
    };
    let settings = probe_settings(server)?;
    Ok(RealtimeProbe {
        stored: Arc::new(snapshot(&shared.credentials.credential_list())),
        metadata: Arc::clone(catalog),
        azure: Arc::new(dispatch),
        vertex: Arc::new(vertex),
        dialer: Arc::new(WebSocketDialer {
            proxy: Arc::clone(&shared.client.policy),
        }),
        verification: TlsPolicy::resolve(&server.config, &shared.environment, None)?.verification,
        settings,
    })
}

fn probe_settings(server: &ServerState) -> Result<RealtimeProbeSettings, BuildError> {
    let shared = &server.shared;
    let sections = &server.config.sections;
    let timeout = shared
        .environment
        .get(CREDENTIAL_TIMEOUT_VARIABLE)
        .map_or(Ok(None), |text| {
            number::<f64>(CREDENTIAL_TIMEOUT_VARIABLE, text)
        })?;
    Ok(RealtimeProbeSettings {
        azure_realtime_protocol: shared
            .environment
            .get(AZURE_PROTOCOL_VARIABLE)
            .filter(|text| !text.is_empty())
            .cloned(),
        credential_timeout_seconds: timeout.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        max_message_size_bytes: sections.openai_realtime.max_message_size_bytes,
    })
}
