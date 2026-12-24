#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use betterlite_server_management::user_update::effects::UserUpdateEffects as _;

use super::BulkState;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[tokio::test]
async fn bulk_route_evicts_the_live_cache_after_late_installation() {
    let server = state_for(&shared_config());
    let route = BulkState::build(&server);
    assert!(Slot::composed(&server.auth_key_lookup).is_none());
    Slot::install(&server).await.unwrap();
    let shared = Slot::composed(&server.auth_key_lookup).unwrap();
    shared
        .cache
        .set(Some("target"), &1_i64, WriteOptions::default())
        .unwrap();
    shared
        .cache
        .set(Some("untouched"), &2_i64, WriteOptions::default())
        .unwrap();
    assert!(shared.cache.get("target", false).is_some());
    let effects = route.effects(
        default_management_auth(None).unwrap(),
        CallerIdentity::default(),
        None,
    );
    let parts = AuditSinkSlot::parts(&server);
    assert!(Arc::ptr_eq(
        effects
            .audit
            .as_ref()
            .expect("a writer store makes the route audit"),
        &parts.sink
    ));
    assert!(Arc::ptr_eq(&effects.audit_spawner, &parts.spawner));
    assert!(Arc::ptr_eq(
        effects.invalidation.as_ref().unwrap(),
        &shared.invalidation
    ));
    effects.evict_user("target").await.unwrap();
    assert!(shared.cache.get("target", false).is_none());
    assert!(shared.cache.get("untouched", false).is_some());
}

#[tokio::test]
async fn bulk_route_does_not_construct_an_independent_invalidation() {
    let server = state_for(&shared_config());
    let route = BulkState::build(&server);
    let effects = route.effects(
        default_management_auth(None).unwrap(),
        CallerIdentity::default(),
        None,
    );
    assert!(effects.invalidation.is_none());
    assert!(Slot::composed(&server.auth_key_lookup).is_none());
}
