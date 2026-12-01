mod body;
mod flow;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::post;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_policy::{
    ClaudeGatewayPolicyInput, ensure_gateway_enabled,
};

use crate::state::ServerState;

// anthropic_endpoints.count_tokens
pub(crate) const COUNT_TOKENS_PATH: &str = "/v1/messages/count_tokens";
// gateway_endpoints registers the same handler under the gateway alias
pub(crate) const GATEWAY_COUNT_TOKENS_PATH: &str = "/claude_code_gateway/v1/messages/count_tokens";
// anthropic_endpoints.event_logging_batch
pub(crate) const EVENT_LOGGING_PATH: &str = "/api/event_logging/batch";

pub(crate) struct MessagesTokenRouteState {
    pub(crate) server: Arc<ServerState>,
    pub(crate) limits: ApiLimits,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) gateway: ClaudeGatewayPolicyInput,
}

impl MessagesTokenRouteState {
    fn from_server(server: &Arc<ServerState>) -> Self {
        Self {
            server: Arc::clone(server),
            limits: ApiLimits::default(),
            request_body: server.config.sections.request_body,
            gateway: ClaudeGatewayPolicyInput::from(&server.config.sections.claude_gateway_policy),
        }
    }
}

pub(crate) fn mount(server: &Arc<ServerState>) -> Router {
    let state = Arc::new(MessagesTokenRouteState::from_server(server));
    Router::new()
        .route(COUNT_TOKENS_PATH, post(flow::count_tokens))
        .route(GATEWAY_COUNT_TOKENS_PATH, post(flow::gateway_count_tokens))
        .route(EVENT_LOGGING_PATH, post(flow::event_logging_batch))
        // B1087's ApiLimits owns the JSON limit; axum's 2 MB extractor default would answer first
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

// LiteLLM registers the gateway alias with its enable guard, which answers before any auth dependency runs
pub(crate) fn gateway_enabled(state: &ServerState) -> bool {
    let policy = ClaudeGatewayPolicyInput::from(&state.config.sections.claude_gateway_policy);
    ensure_gateway_enabled(&policy).is_ok()
}
