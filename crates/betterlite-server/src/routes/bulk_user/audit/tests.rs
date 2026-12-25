#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::build;

#[test]
fn bulk_user_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let audits = build(&state);
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&audits.users.0, &parts.sink));
    assert!(Arc::ptr_eq(&audits.keys.settings, &parts.settings));
    assert!(Arc::ptr_eq(&audits.keys.scheduler, &parts.scheduler));
}
