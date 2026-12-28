#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::credentials::CredentialItem;
use betterlite_config::loader::ConfigLoader;

use super::Slot;
use crate::routes::tests::{empty_config, state_for};

const CONFIG: &str = "
credential_list:
  - credential_name: resident
    credential_info: {}
    credential_values: {api_key: stale}
  - credential_name: same
    credential_info: {team: first}
    credential_values: {api_key: first}
  - credential_name: same
    credential_info: {team: second}
    credential_values: {api_key: second}
";

#[tokio::test]
async fn retains_resident_credentials() {
    let state = state_for(&empty_config());
    let resident: CredentialItem = serde_json::from_str(
        r#"{"credential_name":"resident","credential_info":{},"credential_values":{"api_key":"fresh"}}"#,
    ).unwrap();
    let registry = &state.shared.credentials;
    registry.upsert_credentials(vec![resident.clone()]);
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let slot = Slot::new(&config, &state.shared);
    let handlers = slot.handlers();
    assert!(Arc::ptr_eq(&handlers.registry, registry));
    assert_eq!(registry.find_credential("resident"), Some(resident));
    assert_eq!(registry.credential_list().len(), 3);
    let configured = &config.sections.credential_list.credentials;
    assert_eq!(registry.find_credential("same").as_ref(), configured.get(1));
}
