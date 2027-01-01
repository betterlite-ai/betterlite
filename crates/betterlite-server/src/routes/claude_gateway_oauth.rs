use std::sync::Arc;

use axum::Router;
use betterlite_config::loader::ConfigError;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_management::cli_login_flow::cache::Stores;
use betterlite_server_management::sso;
use betterlite_server_management::sso::settings::Generation;
use betterlite_server_management::sso_login_entry::state::SharedEntropy;
use chrono::Utc;
use tokio::sync::watch;

use crate::api::claude_gateway_oauth::{Gateway, GatewayDependencies, UrlSource, mount};
use crate::routes::with_request_timeout;
use crate::state::ServerState;

fn url_source(settings: Option<watch::Sender<Arc<Generation>>>) -> UrlSource {
    let Some(sender) = settings else {
        return Arc::new(|| Ok::<CustomUrls, ConfigError>(CustomUrls::default()));
    };
    Arc::new(move || {
        let generation = Arc::clone(&sender.borrow());
        sso::custom_urls(&generation)
    })
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (public, stores, entropy, urls) = state.shared.sso.get().map_or_else(
        || {
            (
                None,
                Stores {
                    local: None,
                    redis: None,
                },
                SharedEntropy::default(),
                url_source(None),
            )
        },
        |loaded| {
            (
                Some(loaded.public.clone()),
                loaded.stores.clone(),
                loaded.entropy.clone(),
                url_source(Some(loaded.settings.clone())),
            )
        },
    );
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
