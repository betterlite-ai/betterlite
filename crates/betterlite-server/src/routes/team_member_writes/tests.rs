#![cfg(test)]

use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_state::{AvailableTeams, AvailableTeamsDefect};
use betterlite_server_management::member_request_contracts::members::TeamMemberAddRequest;
use betterlite_server_management::team_member_writes::error::MemberWriteError;

use super::engine::{Engine, build};
use super::respond::respond_error;
use super::service::AddWiring;
use crate::management_effects::fixtures::harness::actor_auth;
use crate::routes::tests::auth_state;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn member_writes_route_audits_through_the_shared_pipeline() {
    let state = auth_state(&shared_config());
    let engine = build(&state);
    let audit = engine
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(&audit.created.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.created.spawner, &parts.spawner));
    assert!(Arc::ptr_eq(&audit.membership.sink, &parts.sink));
    assert!(Arc::ptr_eq(&audit.membership.spawner, &parts.spawner));
}

#[tokio::test]
async fn member_writes_route_evicts_through_the_slot_invalidation() {
    let state = auth_state(&shared_config());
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

// the available_teams check runs before the first database read, so the add answers without a live database
async fn add_error(engine: &Engine) -> MemberWriteError {
    let stores = engine.stores.clone().expect("a database store");
    let request: TeamMemberAddRequest =
        serde_json::from_str(r#"{"team_id":"team-a","member":{"role":"user","user_id":"user-1"}}"#)
            .expect("the member add request");
    let auth = actor_auth().expect("the caller");
    AddWiring::new(engine, &stores)
        .expect("the add route is wired")
        .add(&request, &auth)
        .await
        .unwrap_err()
}

// a wrong-typed available_teams setting is a defect, not an absent setting: the add answers the generic 500
#[tokio::test]
async fn a_malformed_available_teams_setting_answers_internal_error() {
    let mut config = shared_config();
    config.sections.team_state.available_teams =
        AvailableTeams::Invalid(AvailableTeamsDefect::NotAListOfStrings);
    let state = auth_state(&config);
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let engine = build(&state);
    let error = add_error(&engine).await;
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

// team_member_add reads default_internal_user_params per call, so a route built before a stored row applies the stored available_teams
#[tokio::test]
async fn db_override_default_internal_user_params_captured() {
    let mut config = shared_config();
    config.sections.team_state.available_teams =
        AvailableTeams::Configured(vec!["team-a".to_owned()]);
    let state = auth_state(&config);
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let engine = build(&state);
    let stored: JsonValue =
        serde_json::from_str(r#"{"available_teams": "team-a"}"#).expect("the stored row");
    state
        .shared
        .config_sync
        .runtime_overrides
        .set("default_internal_user_params", stored);
    let error = add_error(&engine).await;
    assert_eq!(error.status(), 500);
    assert!(error.to_string().contains("available_teams"));
}
