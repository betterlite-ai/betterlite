use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_policy::ClaudeGatewayPolicyInput;

use crate::api::claude_gateway_settings::{self, ClaudeGatewaySettingsState};
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    claude_gateway_settings::mount(ClaudeGatewaySettingsState {
        policy: ClaudeGatewayPolicyInput::from(&state.config.sections.claude_gateway_policy),
        limits: ApiLimits::default(),
    })
}
