#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;

use super::Slot;
use crate::routes::tests::state_for;

const TENANT: &str = r#"{"metadata": {"logging": [{"callback_name": "langfuse_otel", "callback_type": "success", "callback_vars": {"langfuse_public_key": "pk", "langfuse_secret_key": "sk", "langfuse_host": "https://langfuse.tenant.test"}}]}}"#;

fn loaded(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

// the destinations the tenant check finds with the list the slot hands the next request
fn destinations(slot: &Slot) -> usize {
    let principal: PrincipalFacts = serde_json::from_str(TENANT).unwrap();
    let setup = slot.hosts.refresh(&slot.setup);
    setup
        .tenant_destinations(&principal, &IndexMap::new())
        .destinations
        .len()
}

#[rstest]
#[case::no_config_list("", 0)]
#[case::the_config_list(
    "litellm_settings:\n  provider_url_destination_allowed_hosts: [\"langfuse.tenant.test\"]\n",
    1
)]
#[case::another_config_host(
    "litellm_settings:\n  provider_url_destination_allowed_hosts: [\"other.test\"]\n",
    0
)]
fn db_override_provider_url_destination_allowed_hosts(#[case] yaml: &str, #[case] before: usize) {
    let state = state_for(&loaded(yaml));
    let slot = Slot::new(&state.config, &state.shared);
    // the intake keeps OTel V2 off until its logger is wired; the check itself reads the list either way
    slot.setup
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .settings
        .otel_v2_enabled = true;
    assert_eq!(destinations(&slot), before);
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_provider_url_allowed_hosts(json!(["langfuse.tenant.test"]))
        .unwrap();
    assert_eq!(destinations(&slot), 1);
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_provider_url_allowed_hosts(json!([]))
        .unwrap();
    assert_eq!(destinations(&slot), 0);
}
