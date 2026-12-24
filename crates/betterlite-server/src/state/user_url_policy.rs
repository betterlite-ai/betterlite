use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_http::user_url::validate::UserUrlPolicySource;
use betterlite_server_ops::config_overlay_port::runtime_overrides::url_policy::{
    LiveProviderHosts, LiveUserUrlPolicy,
};

use crate::state::shared::Shared;

// every user url fetcher the server builds reads the stored general_settings row first and the config file under it
#[must_use]
pub fn live_policy(shared: &Shared, config: &Config) -> Arc<dyn UserUrlPolicySource> {
    Arc::new(LiveUserUrlPolicy {
        overrides: Arc::clone(&shared.config_sync.runtime_overrides),
        startup: config.sections.user_url_policy.clone(),
    })
}

// the tenant destination check reads provider_url_destination_allowed_hosts the same way, per request
#[must_use]
pub fn live_hosts(shared: &Shared, config: &Config) -> LiveProviderHosts {
    LiveProviderHosts {
        overrides: Arc::clone(&shared.config_sync.runtime_overrides),
        startup: config
            .sections
            .provider_url_destination
            .allowed_hosts
            .clone(),
    }
}
