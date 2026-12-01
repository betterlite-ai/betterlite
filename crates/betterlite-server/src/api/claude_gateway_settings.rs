mod flow;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_policy::ClaudeGatewayPolicyInput;

pub(crate) const MANAGED_SETTINGS_PATH: &str = "/claude_code_gateway/managed/settings";
pub(crate) const METRICS_PATH: &str = "/claude_code_gateway/v1/metrics";
pub(crate) const LOGS_PATH: &str = "/claude_code_gateway/v1/logs";
pub(crate) const TRACES_PATH: &str = "/claude_code_gateway/v1/traces";

pub(crate) struct ClaudeGatewaySettingsState {
    pub(crate) policy: ClaudeGatewayPolicyInput,
    pub(crate) limits: ApiLimits,
}

pub(crate) fn mount(state: ClaudeGatewaySettingsState) -> Router {
    Router::new()
        .route(MANAGED_SETTINGS_PATH, get(flow::managed_settings))
        .route(METRICS_PATH, post(flow::otlp_metrics))
        .route(LOGS_PATH, post(flow::otlp_logs))
        .route(TRACES_PATH, post(flow::otlp_traces))
        // B1087's ApiLimits bounds the OTLP payload; axum's 2 MB default would answer first
        .layer(DefaultBodyLimit::disable())
        .with_state(Arc::new(state))
}
