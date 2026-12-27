#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use indexmap::IndexMap;
use serde_json::json;

use super::Slot;
use crate::routes::tests::state_in;

fn tenant_endpoint(slot: &Slot, host: &str) -> Option<String> {
    let principal: PrincipalFacts = serde_json::from_value(json!({
        "metadata": {"logging": [{
            "callback_name": "langfuse_otel",
            "callback_vars": {
                "langfuse_public_key": "pk",
                "langfuse_secret_key": "sk",
                "langfuse_host": host
            }
        }]}
    }))
    .unwrap();
    let resolved = slot
        .request_setup()
        .tenant_destinations(&principal, &IndexMap::new());
    assert!(resolved.diagnostics.is_empty());
    resolved
        .destinations
        .first()
        .map(|destination| destination.as_ref().endpoint.clone())
}

#[tokio::test]
async fn db_override_provider_url_destination_allowed_hosts() {
    let environment = BTreeMap::from([("LITELLM_OTEL_V2".to_owned(), "true".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("general_settings:\n  provider_url_destination_allowed_hosts: [old.test]")
    .unwrap();
    let state = state_in(&config, environment);
    let slot = &state.request_intake;
    assert_eq!(
        tenant_endpoint(slot, "old.test").as_deref(),
        Some("https://old.test/api/public/otel")
    );
    assert_eq!(tenant_endpoint(slot, "new.test"), None);
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides
        .set_provider_url_allowed_hosts(json!(["https://NEW.test."]))
        .unwrap();
    assert_eq!(
        tenant_endpoint(slot, "new.test").as_deref(),
        Some("https://new.test/api/public/otel")
    );
    assert_eq!(tenant_endpoint(slot, "old.test"), None);
    assert_eq!(tenant_endpoint(slot, "http://new.test"), None);
    assert_eq!(tenant_endpoint(slot, "new.test:8443"), None);
    overrides.set_provider_url_allowed_hosts(json!([])).unwrap();
    assert_eq!(tenant_endpoint(slot, "new.test"), None);
    assert_eq!(tenant_endpoint(slot, "old.test"), None);
}
