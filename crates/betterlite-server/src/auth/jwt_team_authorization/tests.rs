#![cfg(test)]

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth as auth;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "tests/fixtures/application.rs"]
mod application;
#[path = "../../../../betterlite-auth/src/jwt_team_authorization/tests/fixtures/scenario.rs"]
mod fixtures;
#[path = "../../../../betterlite-auth/src/jwt_team_authorization/tests/fixtures/postgres.rs"]
mod postgres;
use crate::auth::stage_request::StageRequest;
use fixtures::Scenario;

#[rstest::rstest]
#[case::body(r#"{"model":"body"}"#, Some("body"))]
#[case::query("{}", Some("query"))]
#[case::empty(r#"{"model":""}"#, Some(""))]
#[case::null(r#"{"model":null}"#, None)]
#[case::boolean(r#"{"model":true}"#, None)]
#[case::number(r#"{"model":1}"#, None)]
#[case::list(r#"{"model":[]}"#, None)]
#[case::object(r#"{"model":{}}"#, None)]
fn request_model_precedence(#[case] body: &'static str, #[case] expected: Option<&str>) {
    let request = Request::builder()
        .uri("/v1/chat/completions?model=query")
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap();
    let bytes = Bytes::from_static(body.as_bytes());
    let facts = super::request_facts(StageRequest::read(&request, Some(&bytes)));
    assert_eq!(facts.requested_model.as_deref(), expected);
}

#[tokio::test]
async fn stage_is_registered() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"org_alias":"organization"}"#);
    scene.input.provisioning = Some(true);
    let events = Arc::clone(&scene.world.events);
    let seen = Arc::new(AtomicBool::new(false));
    let response = application::serve(scene, &seen).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(seen.load(Ordering::Acquire));
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(bytes.as_ref(), b"reached");
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&String::from("identity:true"))
    );
    assert!(events.lock().unwrap().contains(&String::from("map:db")));
}

#[tokio::test]
async fn failure_stops_downstream() {
    let base = Scenario::default();
    let mut scene = Scenario {
        enforce_rbac: true,
        world: base.world,
        settings: base.settings,
        claim_settings: base.claim_settings,
        input: base.input,
        request: base.request,
        registry: base.registry,
    };
    scene.input.identity.user_id = None;
    scene.world.user = None;
    let seen = Arc::new(AtomicBool::new(false));
    let response = application::serve(scene, &seen).await;
    application::assert_denied(response, &seen).await;
}

#[tokio::test]
async fn header_membership_envelope() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.input.provisioning = Some(true);
    scene.header("a");
    let seen = Arc::new(AtomicBool::new(false));
    let response = application::serve(scene, &seen).await;
    application::assert_denied(response, &seen).await;
}

#[tokio::test]
async fn granting_team_route_envelope() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.world.grant = Some(String::from("a"));
    scene.settings.routes.team_allowed_routes.clear();
    let seen = Arc::new(AtomicBool::new(false));
    let response = application::serve(scene, &seen).await;
    application::assert_denied(response, &seen).await;
}

#[tokio::test]
async fn fallback_route_envelope() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.protected_route();
    let seen = Arc::new(AtomicBool::new(false));
    let response = application::serve(scene, &seen).await;
    application::assert_denied(response, &seen).await;
}

#[tokio::test]
async fn stage_replaces_inherited_admin_role() {
    use crate::auth_context::testing::master_caller;
    use betterlite_auth::auth_identity::roles::Role;
    let mut scene = Scenario::default();
    let caller = master_caller();
    let user = scene.run().await.unwrap();
    assert!(
        !super::execution::project(&caller, &user)
            .principal
            .roles
            .contains(&Role::PlatformAdmin)
    );
    scene.world.user.as_mut().unwrap().user_role = Some(String::from("proxy_admin"));
    let admin = scene.run().await.unwrap();
    assert!(
        super::execution::project(&caller, &admin)
            .principal
            .roles
            .contains(&Role::PlatformAdmin)
    );
}

#[tokio::test]
async fn stage_projects_authorized_identity() {
    use crate::auth_context::testing::master_caller;
    let mut scene = Scenario::default();
    scene.claims(r#"{"org_alias":"organization"}"#);
    let authorized = scene.run().await.unwrap();
    let context = super::execution::project(&master_caller(), &authorized);
    let principal = context.principal;
    assert_eq!(principal.user.unwrap().id, "canonical");
    assert_eq!(principal.teams.first().unwrap().id, "db");
    assert_eq!(principal.organization.unwrap().id, "org");
    assert_eq!(principal.end_user.unwrap().id, "end");
}

#[tokio::test]
async fn buffered_model_selects_team() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"teams":["a","b"]}"#);
    scene.input.provisioning = Some(false);
    scene.request.requested_model = Some(String::from("wanted"));
    scene.world.teams.insert(
        String::from("a"),
        serde_json::from_str(r#"{"team_id":"a","models":["other"]}"#).unwrap(),
    );
    scene.world.teams.insert(
        String::from("b"),
        serde_json::from_str(r#"{"team_id":"b","models":["wanted"]}"#).unwrap(),
    );
    let events = Arc::clone(&scene.world.events);
    let seen = Arc::new(AtomicBool::new(false));
    let response = application::serve(scene, &seen).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(seen.load(Ordering::Acquire));
    assert!(events.lock().unwrap().contains(&String::from("map:b")));
    assert!(!events.lock().unwrap().contains(&String::from("map:a")));
}
