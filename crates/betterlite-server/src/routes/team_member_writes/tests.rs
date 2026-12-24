#![cfg(test)]

use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::team_state::{AvailableTeams, AvailableTeamsDefect};
use betterlite_server_management::member_request_contracts::members::TeamMemberAddRequest;

use super::engine::build;
use super::respond::respond_error;
use super::service::AddWiring;
use crate::management_effects::fixtures::harness::actor_auth;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn member_writes_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let engine = build(&state);
    let audit = engine
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&audit.created.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.created.spawner, &parts.spawner));
    assert!(Arc::ptr_eq(&audit.membership.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.membership.spawner, &parts.spawner));
}

#[tokio::test]
async fn member_writes_route_evicts_through_the_slot_invalidation() {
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

// a wrong-typed available_teams setting is a defect, not an absent setting: the add answers the generic 500
#[tokio::test]
async fn a_malformed_available_teams_setting_answers_internal_error() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let mut engine = build(&state);
    engine.available_teams = AvailableTeams::Invalid(AvailableTeamsDefect::NotAListOfStrings);
    let stores = engine.stores.clone().expect("a database store");
    let request: TeamMemberAddRequest =
        serde_json::from_str(r#"{"team_id":"team-a","member":{"role":"user","user_id":"user-1"}}"#)
            .expect("the member add request");
    let auth = actor_auth().expect("the caller");
    let error = AddWiring::new(&engine, &stores)
        .expect("the add route is wired")
        .add(&request, &auth)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 500);
    assert!(error.to_string().contains("available_teams"));
    let response = respond_error(&error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}
