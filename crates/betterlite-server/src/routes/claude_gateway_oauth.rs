use std::sync::Arc;

use axum::Router;
use betterlite_server_management::cli_login_flow::cache::Stores;
use chrono::Utc;

use crate::api::claude_gateway_oauth::{Gateway, mount};
use crate::routes::with_request_timeout;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (public, stores) = match state.shared.sso.get() {
        Some(loaded) => (Some(loaded.public.clone()), loaded.stores.clone()),
        None => (
            None,
            Stores {
                local: None,
                redis: None,
            },
        ),
    };
    with_request_timeout(mount(Arc::new(Gateway::new(
        &state.config,
        public,
        stores,
        Arc::new(Utc::now),
    ))))
}
