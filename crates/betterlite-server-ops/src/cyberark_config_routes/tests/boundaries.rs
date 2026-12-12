#![cfg(test)]

use super::super::{PATH, PROBE_PATH, router};
use super::fixtures::{Fixture, request};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

#[rstest]
#[case::missing_base(r#"{"cyberark_api_key":"key"}"#, 400)]
#[case::empty_base(r#"{"cyberark_api_base":"","cyberark_api_key":"key"}"#, 400)]
#[case::missing_auth(r#"{"cyberark_api_base":"https://conjur"}"#, 400)]
#[case::empty_key(r#"{"cyberark_api_base":"https://conjur","cyberark_api_key":""}"#, 400)]
#[case::only_cert(r#"{"cyberark_api_base":"https://conjur","client_cert":"cert"}"#, 400)]
#[case::only_key(
    r#"{"cyberark_api_base":"https://conjur","client_key":"private"}"#,
    400
)]
#[case::key(
    r#"{"cyberark_api_base":"https://conjur","cyberark_api_key":"key"}"#,
    200
)]
#[case::certificate(
    r#"{"cyberark_api_base":"https://conjur","client_cert":"cert","client_key":"private"}"#,
    200
)]
#[case::field(r#"{"cyberark_api_key":22}"#, 422)]
#[case::array("[]", 422)]
#[case::malformed("{", 422)]
#[tokio::test]
async fn credentials_and_body_validation(#[case] body: &str, #[case] status: u16) {
    let fixture = Fixture::new();
    fixture
        .state
        .runtime
        .lock()
        .unwrap()
        .environment
        .boot
        .clear();
    let (actual, reply) = request(&router(fixture.state.clone()), "POST", PATH, body).await;
    assert_eq!(actual, status);
    assert_eq!(fixture.store.row.lock().unwrap().is_some(), status == 200);
    assert_eq!(
        fixture.initializations.lock().unwrap().len(),
        usize::from(status == 200)
    );
    if status == 200 {
        assert_eq!(reply["status"], "success");
    }
}

#[rstest]
#[case::viewer_read(Role::PlatformViewer, "GET", PATH, 500)]
#[case::viewer_save(Role::PlatformViewer, "POST", PATH, 403)]
#[case::viewer_delete(Role::PlatformViewer, "DELETE", PATH, 403)]
#[case::viewer_probe(Role::PlatformViewer, "POST", PROBE_PATH, 403)]
#[case::member(Role::TeamMember, "GET", PATH, 403)]
#[case::admin_read(Role::PlatformAdmin, "GET", PATH, 500)]
#[case::admin_save(Role::PlatformAdmin, "POST", PATH, 500)]
#[case::admin_delete(Role::PlatformAdmin, "DELETE", PATH, 500)]
#[case::admin_probe(Role::PlatformAdmin, "POST", PROBE_PATH, 400)]
#[tokio::test]
async fn roles_precede_database(
    #[case] role: Role,
    #[case] method: &str,
    #[case] path: &str,
    #[case] status: u16,
) {
    let mut fixture = Fixture::new();
    fixture.state.database = None;
    let mut caller = master_caller();
    caller.principal.roles = vec![role];
    caller.principal.source_key.0 = None;
    let response = router(fixture.state)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .extension(caller)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
}

#[tokio::test]
async fn viewer_get_masks_both_secrets() {
    let fixture = Fixture::new();
    *fixture.store.row.lock().unwrap() = Some(
        serde_json::from_str(r#"{"cyberark_api_key":"api-secret","client_key":"private-secret"}"#)
            .unwrap(),
    );
    let mut caller = master_caller();
    caller.principal.roles = vec![Role::PlatformViewer];
    caller.principal.source_key.0 = None;
    let response = router(fixture.state)
        .oneshot(
            Request::get(PATH)
                .extension(caller)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let read: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(read["values"].as_object().unwrap().len(), 2);
    assert_ne!(read["values"]["cyberark_api_key"], "api-secret");
    assert_ne!(read["values"]["client_key"], "private-secret");
}

#[tokio::test]
async fn authentication_body_limit_and_redaction() {
    let fixture = Fixture::new();
    let app = router(fixture.state);
    let unauthenticated = app
        .clone()
        .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauthenticated.status().as_u16(), 401);
    let oversized = app
        .clone()
        .oneshot(
            Request::post(PATH)
                .extension(master_caller())
                .body(Body::from(vec![b' '; 0x0001_0001]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oversized.status().as_u16(), 413);
    let (status, error) = request(
        &app,
        "POST",
        PATH,
        r#"{"client_key":{"value":"private-secret"}}"#,
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(error["detail"][0]["loc"][1], "client_key");
    assert!(!error.to_string().contains("private-secret"));
}
