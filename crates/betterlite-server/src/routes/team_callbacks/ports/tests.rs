#![cfg(test)]

use std::ptr::addr_eq;
use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::team_callback_audit;

#[test]
fn team_callbacks_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let audit = team_callback_audit(&state);
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(&audit.clock, &parts.clock));
    assert!(Arc::ptr_eq(&audit.new_id, &parts.new_id));
    assert!(Arc::ptr_eq(&audit.spawner, &parts.spawner));
    assert!(addr_eq(
        Arc::as_ptr(&audit.writer),
        Arc::as_ptr(&parts.sink)
    ));
}
