use std::sync::Arc;

use axum::Router;
use axum::routing::{any, post};

use crate::tool_policy_routes::handlers::update_policy;
use crate::tool_policy_routes::state::ToolPolicyState;
use crate::tool_reports;

pub const POLICY_PATH: &str = "/v1/tool/policy";

// The static write route goes in first; the shared suffix dispatcher answers every other /v1/tool path.
#[must_use]
pub fn routes(state: ToolPolicyState) -> Router {
    Router::new()
        .route(POLICY_PATH, post(update_policy))
        .route(tool_reports::TOOL_REPORTS_PATH, any(tool_reports::dispatch))
        .with_state(Arc::new(state))
}
