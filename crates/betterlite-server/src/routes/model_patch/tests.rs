#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn model_patch_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let route = super::route_state(&state);
    let audit = route
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = Slot::parts(&state);
    assert!(Arc::ptr_eq(audit, &parts.sink));
    assert!(Arc::ptr_eq(&route.audit_spawner, &parts.spawner));
}
