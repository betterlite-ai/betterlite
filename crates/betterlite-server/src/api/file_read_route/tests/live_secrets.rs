use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;

use super::super::production::server_sdk;
use crate::routes::tests::state_for;

#[test]
fn live_production_reads_share_the_server_live_secrets() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap();
    let state = state_for(&config);
    let sdk = server_sdk(&config, &state.shared);
    let held = &sdk.reads.secrets;
    let shared = &state.shared.live_secrets;
    assert!(Arc::ptr_eq(&held.lookup, &shared.lookup));
    assert!(Arc::ptr_eq(&held.environment, &shared.environment));
}
