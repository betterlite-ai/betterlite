use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::claude_plugin_access::auth::production_key_auth;
use crate::api::claude_plugin_access::{ClaudePluginAccessState, database_store, mount};
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let access = ClaudePluginAccessState {
        store: database_store(state),
        key_auth: production_key_auth(state),
        limits: ApiLimits::default(),
    };
    mount(access)
}
