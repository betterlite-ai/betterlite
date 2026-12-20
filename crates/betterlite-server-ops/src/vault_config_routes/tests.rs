#![cfg(test)]

pub(crate) mod fixtures;
mod postgres;

use self::fixtures::{Fixture, request};
use super::{PATH, PROBE_PATH, router};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_read_dispatch::http_transport::{
    DEFAULT_TIMEOUT, HttpMethod, MAX_RESPONSE_BYTES, TlsVerification,
};
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use std::sync::atomic::Ordering;
use tower::ServiceExt as _;

#[tokio::test]
async fn merge_encrypt_mask_and_audit() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, r#"{"vault_addr":"https://vault","vault_token":"secret-token","vault_namespace":"root"}"#).await.0, 200);
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"vault_token":null,"vault_namespace":""}"#
        )
        .await
        .0,
        200
    );
    assert_saved_state(&fixture);
    let (_, read) = request(&app, "GET", PATH, "").await;
    assert_eq!(read["config_type"], "hashicorp_vault");
    assert_eq!(read["values"]["vault_addr"], "https://vault");
    assert_ne!(read["values"]["vault_token"], "secret-token");
    assert_eq!(read["values"].as_object().unwrap().len(), 2);
    assert_eq!(
        read["field_schema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        13
    );
    assert_update_audits(&fixture);
}

fn assert_saved_state(fixture: &Fixture) {
    let stored = fixture.store.row.lock().unwrap().clone().unwrap();
    assert!(!stored.to_string().contains("secret-token"));
    assert!(!stored.to_string().contains("https://vault"));
    assert_eq!(fixture.values()["HCP_VAULT_TOKEN"], "secret-token");
    assert!(!fixture.values().contains_key("HCP_VAULT_NAMESPACE"));
    assert_eq!(
        fixture
            .state
            .runtime
            .lock()
            .unwrap()
            .marker
            .vault_last_config,
        Some(stored)
    );
}

fn assert_update_audits(fixture: &Fixture) {
    let audits = fixture.audit.0.lock().unwrap();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0].action, AuditAction::Created);
    assert_eq!(audits[1].action, AuditAction::Updated);
    assert_eq!(audits[1].changed_by.as_deref(), Some("operator"));
    assert!(
        !audits[1]
            .updated_values
            .as_ref()
            .unwrap()
            .to_string()
            .contains("secret-token")
    );
    drop(audits);
}

#[rstest]
#[case::absent(None, 200, AuditAction::Created)]
#[case::null(Some("null"), 200, AuditAction::Updated)]
#[case::empty(Some("{}"), 400, AuditAction::Created)]
#[tokio::test]
async fn stored_presence_controls_fallback(
    #[case] row: Option<&str>,
    #[case] status: u16,
    #[case] action: AuditAction,
) {
    let fixture = Fixture::new();
    fixture.seed_environment();
    *fixture.store.row.lock().unwrap() = row.map(|text| serde_json::from_str(text).unwrap());
    let app = router(fixture.state.clone());
    let (_, before) = request(&app, "GET", PATH, "").await;
    let count = if row == Some("{}") { 0 } else { 13 };
    assert_eq!(before["values"].as_object().unwrap().len(), count);
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, status);
    if status == 200 {
        let audits = fixture.audit.0.lock().unwrap();
        assert_eq!(audits[0].action, action);
        assert!(
            audits[0]
                .before_value
                .as_ref()
                .unwrap()
                .to_string()
                .contains("vault_token")
        );
        drop(audits);
    } else {
        assert!(fixture.audit.0.lock().unwrap().is_empty());
    }
}

#[rstest]
#[case::no_address(r#"{"vault_token":"token"}"#, 400)]
#[case::no_auth(r#"{"vault_addr":"https://vault"}"#, 400)]
#[case::half_approle(r#"{"vault_addr":"https://vault","approle_role_id":"id"}"#, 400)]
#[case::secret_only(r#"{"vault_addr":"https://vault","approle_secret_id":"id"}"#, 400)]
#[case::key_only(r#"{"vault_addr":"https://vault","client_key":"key"}"#, 400)]
#[case::half_cert(r#"{"vault_addr":"https://vault","client_cert":"cert"}"#, 400)]
#[case::empty_address(r#"{"vault_addr":"","vault_token":"token"}"#, 400)]
#[case::token(r#"{"vault_addr":"https://vault","vault_token":"token"}"#, 200)]
#[case::approle(
    r#"{"vault_addr":"https://vault","approle_role_id":"id","approle_secret_id":"secret"}"#,
    200
)]
#[case::cert(
    r#"{"vault_addr":"https://vault","client_cert":"cert","client_key":"key"}"#,
    200
)]
#[tokio::test]
async fn validates_before_runtime_write(#[case] body: &str, #[case] status: u16) {
    let fixture = Fixture::new();
    assert_eq!(
        request(&router(fixture.state.clone()), "POST", PATH, body)
            .await
            .0,
        status
    );
    assert_eq!(fixture.store.row.lock().unwrap().is_some(), status == 200);
    assert_eq!(fixture.values().is_empty(), status != 200);
}

#[rstest]
#[case::viewer_get(Role::PlatformViewer, "GET", PATH, 200, "")]
#[case::viewer_post(
    Role::PlatformViewer,
    "POST",
    PATH,
    403,
    "Only admin users can update config overrides"
)]
#[case::viewer_delete(
    Role::PlatformViewer,
    "DELETE",
    PATH,
    403,
    "Only admin users can delete config overrides"
)]
#[case::viewer_probe(
    Role::PlatformViewer,
    "POST",
    PROBE_PATH,
    403,
    "Only admin users can test Vault connection"
)]
#[case::member_get(
    Role::TeamMember,
    "GET",
    PATH,
    403,
    "Only admin users can view config overrides"
)]
#[tokio::test]
async fn role_boundaries(
    #[case] role: Role,
    #[case] method: &str,
    #[case] path: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let fixture = Fixture::new();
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
    if status == 403 {
        let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
        let reply: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["detail"], detail);
    }
}

#[tokio::test]
async fn database_is_required_except_for_probe() {
    let mut fixture = Fixture::new();
    fixture.seed_environment();
    fixture.state.database = None;
    let app = router(fixture.state.clone());
    let (status, body) = request(&app, "GET", PATH, "").await;
    assert_eq!(status, 500);
    assert_eq!(
        body["detail"],
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 500);
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 500);
    assert_eq!(request(&app, "POST", PROBE_PATH, "").await.0, 400);
    let response = app
        .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
}

#[tokio::test]
async fn delete_twice_clears_and_audits_once() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"vault_addr":"https://vault","vault_token":"token"}"#
        )
        .await
        .0,
        200
    );
    *fixture.store.row.lock().unwrap() = Some(JsonValue::Bool(true));
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    fixture.seed_environment();
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert!(!fixture.values().contains_key("HCP_VAULT_TOKEN"));
    let runtime = fixture.state.runtime.lock().unwrap();
    assert!(runtime.marker.vault_last_config.is_none());
    assert!(runtime.control.vault_client().is_none());
    drop(runtime);
    let audits = fixture.audit.0.lock().unwrap();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[1].action, AuditAction::Deleted);
    assert_eq!(
        audits[1].before_value,
        Some(JsonValue::String(r#"{"config":{}}"#.to_owned()))
    );
    drop(audits);
}

#[tokio::test]
async fn active_probe_uses_login_namespace() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, r#"{"vault_addr":"https://vault/base","vault_token":"token","vault_namespace":"root","vault_login_namespace":"login","vault_secret_namespace":"secrets"}"#).await.0, 200);
    {
        let mut runtime = fixture.state.runtime.lock().unwrap();
        runtime.environment.overlay.insert(
            "HCP_VAULT_ADDR".to_owned(),
            Some("https://changed".to_owned()),
        );
        runtime.environment.overlay.insert(
            "HCP_VAULT_TOKEN".to_owned(),
            Some("changed-token".to_owned()),
        );
        drop(runtime);
    };
    assert_eq!(
        request(&app, "POST", PROBE_PATH, r#"{"url":"https://attacker"}"#)
            .await
            .0,
        200
    );
    let calls = fixture.exchange.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url, "https://vault/base/v1/auth/token/lookup-self");
    assert_eq!(calls[0].headers[0].0, "x-vault-token");
    assert_eq!(calls[0].headers[0].1.expose(), "token");
    assert_eq!(calls[0].headers[1].0, "x-vault-namespace");
    assert_eq!(calls[0].headers[1].1.expose(), "login");
    assert!(calls[0].body.is_none());
    assert_eq!(calls[0].method, HttpMethod::Get);
    assert!(!calls[0].follow_redirects);
    assert_eq!(calls[0].timeout, DEFAULT_TIMEOUT);
    assert_eq!(calls[0].max_response_bytes, MAX_RESPONSE_BYTES);
    assert_eq!(calls[0].tls, TlsVerification::Enabled);
    assert!(calls[0].certificate.is_none());
    drop(calls);
}

#[rstest]
#[case::auth(
    r#"{"vault_addr":"https://vault","approle_role_id":"id","approle_secret_id":"secret"}"#,
    "Vault authentication failed"
)]
#[case::validation(
    r#"{"vault_addr":"https://vault","vault_token":"secret"}"#,
    "Vault token validation failed"
)]
#[tokio::test]
async fn probe_failures_are_distinct_and_redacted(#[case] body: &str, #[case] message: &str) {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, body).await.0, 200);
    fixture.exchange.status.store(403, Ordering::SeqCst);
    let (status, error) = request(&app, "POST", PROBE_PATH, "").await;
    assert_eq!(status, 502);
    assert_eq!(error["detail"], message);
    assert!(!error.to_string().contains("secret"));
}

#[tokio::test]
async fn request_body_is_bounded() {
    let fixture = Fixture::new();
    let response = router(fixture.state)
        .oneshot(
            Request::post(PATH)
                .extension(master_caller())
                .body(Body::from(vec![b' '; 0x0001_0001]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
    drop(to_bytes(response.into_body(), 0x0001_0000).await.unwrap());
}

#[rstest]
#[case::timeout(0, 502)]
#[case::below(199, 502)]
#[case::first(200, 200)]
#[case::last(299, 200)]
#[case::redirect(300, 502)]
#[tokio::test]
async fn probe_status_boundaries(#[case] upstream: u16, #[case] status: u16) {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"vault_addr":"https://vault","vault_token":"token"}"#
        )
        .await
        .0,
        200
    );
    fixture.exchange.status.store(upstream, Ordering::SeqCst);
    let (actual, body) = request(&app, "POST", PROBE_PATH, "").await;
    assert_eq!(actual, status);
    if status == 200 {
        assert_eq!(body["status"], "success");
        assert_eq!(
            body["message"],
            "Successfully connected to Vault at https://vault"
        );
    } else {
        assert_eq!(body["detail"], "Vault token validation failed");
    }
    let calls = fixture.exchange.calls.lock().unwrap();
    assert_eq!(calls[0].headers.len(), 1);
}

#[test]
fn diagnostics_are_redacted() {
    use super::error::RouteError;
    use betterlite_server_management::config_override_support::state::SecretManagerInitError;
    let error = RouteError::Initialize(SecretManagerInitError {
        message: "credential".to_owned(),
    });
    assert_eq!(format!("{error:?}"), "Failed to initialize Vault");
}

#[rstest]
#[case::field(r#"{"vault_token":{"credential":"secret"}}"#, Some("vault_token"))]
#[case::shape(r#"["secret"]"#, None)]
#[case::json(r#"{"secret""#, None)]
#[tokio::test]
async fn request_decode_errors_are_redacted(#[case] body: &str, #[case] field: Option<&str>) {
    let fixture = Fixture::new();
    let (status, error) = request(&router(fixture.state.clone()), "POST", PATH, body).await;
    assert_eq!(status, 422);
    assert_eq!(error["detail"][0]["loc"][0], "body");
    assert_eq!(error["detail"][0]["loc"][1].as_str(), field);
    assert!(!error.to_string().contains("secret"));
    assert!(fixture.values().is_empty());
    assert!(fixture.store.row.lock().unwrap().is_none());
}
