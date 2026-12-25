use std::sync::Arc;

use axum::Router;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_management::cli_login_flow::cache::Stores;
use betterlite_server_management::sso_login_entry::state::SharedEntropy;
use chrono::Utc;

use crate::api::claude_gateway_oauth::{Gateway, GatewayDependencies, mount};
use crate::routes::with_request_timeout;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (public, stores, urls, entropy) = match state.shared.sso.get() {
        Some(loaded) => (
            Some(loaded.public.clone()),
            loaded.stores.clone(),
            loaded.urls.clone(),
            loaded.entropy.clone(),
        ),
        None => (
            None,
            Stores {
                local: None,
                redis: None,
            },
            CustomUrls::default(),
            SharedEntropy::default(),
        ),
    };
    with_request_timeout(mount(Arc::new(Gateway::new(
        &state.config,
        GatewayDependencies {
            urls,
            public,
            stores,
            entropy,
        },
        Arc::new(Utc::now),
    ))))
}
