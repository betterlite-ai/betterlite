#![cfg(test)]

mod tenant;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use serde_json::json;

use crate::routes::tests::state_in;
use crate::state::ServerState;

fn state_with_tenant_host() -> Arc<ServerState> {
    let environment = BTreeMap::from([("LITELLM_OTEL_V2".to_owned(), "true".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("general_settings: {provider_url_destination_allowed_hosts: [old.test]}")
    .unwrap();
    state_in(&config, environment)
}

#[tokio::test]
async fn db_override_provider_url_destination_allowed_hosts() {
    let state = state_with_tenant_host();
    let slot = &state.request_intake;
    assert_eq!(
        slot.request_setup().settings.allowed_hosts,
        [AllowedDestination::parse("old.test").unwrap()]
    );
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides
        .set_provider_url_allowed_hosts(json!(["https://NEW.test."]))
        .unwrap();
    assert_eq!(
        slot.request_setup().settings.allowed_hosts,
        [AllowedDestination::parse("https://new.test:443").unwrap()]
    );
    overrides.set_provider_url_allowed_hosts(json!([])).unwrap();
    assert!(slot.request_setup().settings.allowed_hosts.is_empty());
}
