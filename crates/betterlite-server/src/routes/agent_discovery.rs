use std::sync::Arc;

use axum::Router;
use betterlite_config::tls::{Verification, VerifySetting};
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};

use crate::api::a2a_discover::discovery::DEFAULT_DISCOVERY_TIMEOUT;
use crate::api::a2a_discover::source::LiveDiscovery;
use crate::api::a2a_discover::{self, A2aDiscoverState};
use crate::state::ServerState;

mod tests;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    a2a_discover::routes(A2aDiscoverState {
        discovery: Arc::new(live(state)),
    })
}

fn live(state: &ServerState) -> LiveDiscovery {
    let policy = &state.config.sections.user_url_policy;
    // LiteLLM pins HTTPS by the module flag even when SSL_VERIFY overrides the transport.
    let verification = match &state.config.litellm_settings.ssl_verify {
        Some(VerifySetting::Bool(false)) => Verification::Disabled,
        None | Some(VerifySetting::Bool(true) | VerifySetting::Path(_)) => Verification::Enabled,
    };
    LiveDiscovery {
        client: state.shared.client.clone(),
        urls: UserUrlFetcher {
            validator: UrlValidator::new(
                SystemResolver,
                &policy.user_url_allowed_hosts,
                &verification,
            ),
            validation: policy.user_url_validation,
        },
        timeout: DEFAULT_DISCOVERY_TIMEOUT,
    }
}
