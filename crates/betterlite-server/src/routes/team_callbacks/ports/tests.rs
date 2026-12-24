#![cfg(test)]

use std::sync::Arc;

use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_management::team_callback_policy::audit::TeamAuditWriter;

use crate::routes::team_callbacks::routes;
use crate::routes::tests::{empty_config, state_for};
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
    let writer: Arc<dyn TeamAuditWriter> = Arc::<AuditEventSink>::clone(&parts.sink);
    assert!(Arc::ptr_eq(&audit.writer, &writer));
}

#[test]
fn router_holds_shared_audit_sink() {
    let state = state_for(&empty_config());
    let parts = AuditSinkSlot::parts(&state);
    let before = Arc::strong_count(&parts.sink);
    let router = routes(&state);
    assert!(Arc::strong_count(&parts.sink) > before);
    drop(router);
    assert_eq!(Arc::strong_count(&parts.sink), before);
}
