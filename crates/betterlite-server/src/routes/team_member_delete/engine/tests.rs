#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::build;

#[test]
fn member_delete_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let engine = build(&state);
    let audit = engine
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&audit.membership.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.membership.spawner, &parts.spawner));
    assert!(Arc::ptr_eq(&audit.key_audit.settings, &parts.settings));
}

#[tokio::test]
async fn member_delete_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let engine = build(&state);
    let invalidation = engine
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}
