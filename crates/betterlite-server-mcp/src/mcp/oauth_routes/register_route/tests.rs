#![cfg(test)]

use axum::http::StatusCode;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use rstest::rstest;

use crate::mcp::oauth_routes::tests::testing::{
    COOKIE_KEY, DetailBody, ErrorBody, FakeAuth, FakeFlows, harness_with, login_cookie,
    oauth_server, post_json, response_as, send, server,
};

const SERVER: &str = "test-oauth-1";
const REGISTER: &str = "/v1/mcp/server/oauth/test-oauth-1/register";
const KEY: &str = "Bearer sk-register-key";

#[tokio::test]
async fn the_body_defaults_apply_when_the_keys_are_absent() {
    let (app, flows, auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, post_json(REGISTER, &[("authorization", KEY)], "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let register = format!(
        "register path={REGISTER} server={SERVER} client_name=Some(\"\") grant_types=Some([]) response_types=Some([]) method=Some(\"\") fallback={SERVER} persist=false redirects=None"
    );
    assert_eq!(
        flows.calls.entries(),
        vec!["redirect_uris None".to_owned(), register]
    );
    let authenticate = format!(
        "authenticate method=POST api_key=sk-register-key data={{\"server_id\":\"{SERVER}\"}}"
    );
    assert_eq!(auth.calls.entries(), vec![authenticate]);
}

#[tokio::test]
async fn explicit_nulls_stay_null() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let body = r#"{"client_name":null,"grant_types":null,"response_types":null,"token_endpoint_auth_method":null}"#;
    let response = send(app, post_json(REGISTER, &[("authorization", KEY)], body)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    let register = &calls[1];
    assert!(register.contains(" client_name=None "), "{register}");
    assert!(register.contains(" grant_types=None "), "{register}");
    assert!(register.contains(" response_types=None "), "{register}");
    assert!(register.contains(" method=None "), "{register}");
}

#[tokio::test]
async fn the_path_server_id_is_the_fallback_client_id() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let path = "/v1/mcp/server/oauth/by-name/register";
    let response = send(app, post_json(path, &[("authorization", KEY)], "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    let register = &calls[1];
    assert!(
        register.contains(&format!(" server={SERVER} ")),
        "{register}"
    );
    assert!(register.contains(" fallback=by-name "), "{register}");
}

#[rstest]
#[case(Some("proxy_admin"), true)]
#[case(Some("proxy_admin_viewer"), false)]
#[case(None, false)]
#[tokio::test]
async fn persist_credentials_only_for_a_full_admin(
    #[case] role: Option<&str>,
    #[case] persist: bool,
) {
    let auth = FakeAuth::default().with_role(role.map(str::to_owned));
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        auth,
    );
    send(app, post_json(REGISTER, &[("authorization", KEY)], "{}")).await;
    let calls = flows.calls.entries();
    assert!(
        calls[1].contains(&format!(" persist={persist} ")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn the_validated_redirect_uris_reach_the_flow() {
    let validating =
        FakeFlows::default().with_redirect_uris(vec!["https://a.example.test/cb".to_owned()]);
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        validating,
        FakeAuth::default(),
    );
    let body = r#"{"redirect_uris":["https://a.example.test/cb","https://b.example.test/cb"]}"#;
    let response = send(app, post_json(REGISTER, &[("authorization", KEY)], body)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert!(calls[0].contains("https://b.example.test/cb"), "{calls:?}");
    assert!(
        calls[1].contains("redirects=Some([\"https://a.example.test/cb\"])"),
        "{calls:?}"
    );
}

#[rstest]
#[case(r#"{"client_name":5}"#, "the client_name field must be a string")]
#[case(r#"{"grant_types":"code"}"#, "the grant_types field must be a list")]
#[case(r#"{"response_types":5}"#, "the response_types field must be a list")]
#[case(
    r#"{"token_endpoint_auth_method":5}"#,
    "the token_endpoint_auth_method field must be a string"
)]
#[tokio::test]
async fn a_wrong_typed_field_answers_400_naming_the_field(
    #[case] body: &str,
    #[case] expected: &str,
) {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, post_json(REGISTER, &[("authorization", KEY)], body)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail: DetailBody<String> = response_as(response).await;
    assert_eq!(detail.detail, expected);
    // the redirect_uris lookup runs before the field defaults, and the register flow never runs
    assert_eq!(flows.calls.entries(), vec!["redirect_uris None".to_owned()]);
}

#[tokio::test]
async fn an_unparsable_body_answers_400_after_authentication() {
    let (app, _flows, auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(
        app,
        post_json(REGISTER, &[("authorization", KEY)], "not json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: ErrorBody = response_as(response).await;
    assert!(!body.error.message.is_empty());
    let calls = auth.calls.entries();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("api_key=sk-register-key"), "{calls:?}");
    assert!(calls[0].contains("data={}"), "{calls:?}");
}

#[tokio::test]
async fn an_unparsable_body_wins_over_a_missing_server() {
    let (app, flows, _auth) = harness_with(None, false, FakeFlows::default(), FakeAuth::default());
    let response = send(
        app,
        post_json(REGISTER, &[("authorization", KEY)], "not json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(flows.calls.entries().is_empty());
}

#[tokio::test]
async fn an_unparsable_body_wins_over_a_rejected_key() {
    let failure = AuthFailure::Http {
        detail: "Authentication Error, no api key passed in.".to_owned(),
        param: None,
        status_code: 401,
        invalid_virtual_key: false,
    };
    let denying = FakeAuth::default().with_failure(failure);
    let (app, _flows, auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        denying,
    );
    let response = send(
        app,
        post_json(REGISTER, &[("authorization", KEY)], "not json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(auth.calls.entries().len(), 1);
}

#[tokio::test]
async fn a_cookie_alone_does_not_authenticate() {
    let failure = AuthFailure::Http {
        detail: "Authentication Error, no api key passed in.".to_owned(),
        param: None,
        status_code: 401,
        invalid_virtual_key: false,
    };
    let denying = FakeAuth::default().with_failure(failure);
    let (app, _flows, auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        denying,
    );
    let cookie = login_cookie(&format!(r#"{{"key":"{COOKIE_KEY}","login_method":"sso"}}"#));
    let header = format!("token={cookie}");
    let response = send(
        app,
        post_json(REGISTER, &[("cookie", header.as_str())], "{}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(auth.calls.entries()[0].contains("api_key= data="));
}

#[tokio::test]
async fn the_body_reaches_the_auth_port() {
    let (app, _flows, auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let body = r#"{"client_name":"client-x"}"#;
    let response = send(app, post_json(REGISTER, &[("authorization", KEY)], body)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = auth.calls.entries();
    assert!(
        calls[0].contains(r#""client_name":"client-x""#),
        "{calls:?}"
    );
}

#[tokio::test]
async fn register_does_not_gate_on_the_auth_type() {
    let configured = server(SERVER, r#","auth_type":"api_key""#);
    let (app, _flows, _auth) = harness_with(
        Some(configured),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, post_json(REGISTER, &[("authorization", KEY)], "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
}
