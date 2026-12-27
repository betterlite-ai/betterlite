use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_core::api::summary_model_access::settings::read_summary_settings;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, GoogleAuth};

use super::chat::GatewayChatCompletion;
use super::{
    GatewayParts, GatewaySetupError, cache, call_settings, context, gateway_selector, host,
};
use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

// the deployments a gateway resolves a call against: config.yaml's for the route and the proxy router, a user_config router's own
pub(super) struct GatewayRows<'rows> {
    pub(super) config: &'rows Config,
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) calls: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
}

// litellm_settings and general_settings are module globals every Router reads, so only the rows come from the router's config
pub(super) fn gateway_parts(
    state: &ServerState,
    rows: GatewayRows<'_>,
    clock: host::Clock,
    vertex_google: GoogleAuth,
    vertex_credential_clock: Arc<dyn CredentialClock>,
) -> GatewayParts {
    let config = &state.config;
    let host = host::build(
        state,
        rows.config,
        clock,
        vertex_google,
        vertex_credential_clock,
    )
    .map(Arc::new)
    .map_err(Arc::new);
    GatewayParts {
        settings: call_settings(config),
        summary_model: read_summary_settings(Some(&config.sections.summary_model_access)).0,
        polyfill: context::GatewayPolyfill::new(config, &rows.executor),
        executor: rows.executor,
        host,
        selector: gateway_selector(),
        chat: rows
            .calls
            .map(|calls| GatewayChatCompletion {
                calls,
                context: None,
            })
            .map_err(GatewaySetupError::Chat),
        cache: cache::GatewayCache::new(
            config,
            &state.shared.environment,
            Arc::clone(&state.shared.config_sync.runtime_overrides),
        ),
        redactor: Arc::clone(&state.redactor),
    }
}
