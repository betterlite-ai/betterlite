#![cfg(test)]

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_mcp::server_record::MCPServer;
use jsonwebtoken::Algorithm;
use rstest::rstest;

use super::route_auth;
use crate::mcp::management_visibility::user_is_full_admin;
use crate::mcp::oauth_routes::OauthRouteError;
use crate::mcp::oauth_routes::OauthRoutes;
use crate::mcp::oauth_routes::ports::RequestParts;
use crate::mcp::oauth_routes::tests::testing::{
    COOKIE_KEY, FakeAuth, FakeFlows, FakeSessions, delegate_server, get_with, json, login_cookie,
    oauth_server, registry, routes, server, server_named, sign,
};
use crate::mcp::oauth_routes::wire::request_snapshot;

const SERVER: &str = "test-oauth-1";
const AUTHORIZE: &str = "/v1/mcp/server/oauth/test-oauth-1/authorize";
const TOKEN: &str = "/v1/mcp/server/oauth/test-oauth-1/token";
const EMPTY_DATA: &str = r#"{"server_id":"test-oauth-1"}"#;

fn state(
    servers: Vec<MCPServer>,
    auth: FakeAuth,
) -> OauthRoutes<FakeFlows, FakeAuth, FakeSessions> {
    routes(
        FakeFlows::default(),
        auth,
        FakeSessions::default(),
        registry(servers),
    )
}

fn snapshot(path: &str, headers: &[(&str, &str)]) -> RequestParts {
    let uri = format!("http://proxy.example.test{path}");
    let (parts, _body) = get_with(&uri, headers).into_parts();
    request_snapshot(&parts)
}

fn form_snapshot(path: &str) -> RequestParts {
    snapshot(
        path,
        &[("content-type", "application/x-www-form-urlencoded")],
    )
}

fn login_cookie_header() -> String {
    let cookie = login_cookie(&format!(r#"{{"key":"{COOKIE_KEY}","login_method":"sso"}}"#));
    format!("token={cookie}")
}

fn authenticate_line(method: &str, api_key: &str, data: &str) -> String {
    format!("authenticate method={method} api_key={api_key} data={data}")
}

fn called(app: &OauthRoutes<FakeFlows, FakeAuth, FakeSessions>) -> Vec<String> {
    app.route_auth.calls.entries()
}

fn assert_anonymous(auth: &UserAPIKeyAuth) {
    assert!(!user_is_full_admin(auth));
    assert!(!user_api_key_has_admin_view(auth));
}

#[rstest]
#[case("Bearer sk-header")]
#[case("sk-raw")]
#[tokio::test]
async fn the_authorization_header_is_passed_through_untouched(#[case] header: &str) {
    let app = state(vec![oauth_server(SERVER)], FakeAuth::default());
    let request = snapshot(AUTHORIZE, &[("authorization", header)]);
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert_eq!(
        called(&app),
        vec![authenticate_line("GET", header, EMPTY_DATA)]
    );
}

#[tokio::test]
async fn the_cookie_key_becomes_a_bearer_key() {
    let app = state(vec![oauth_server(SERVER)], FakeAuth::default());
    let cookie = login_cookie_header();
    let request = snapshot(AUTHORIZE, &[("cookie", cookie.as_str())]);
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    let expected = authenticate_line("GET", "Bearer sk-cookie-login", EMPTY_DATA);
    assert_eq!(called(&app), vec![expected]);
}

#[tokio::test]
async fn the_authorization_header_wins_over_the_cookie() {
    let app = state(vec![oauth_server(SERVER)], FakeAuth::default());
    let cookie = login_cookie_header();
    let request = snapshot(
        AUTHORIZE,
        &[
            ("authorization", "Bearer sk-header"),
            ("cookie", cookie.as_str()),
        ],
    );
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert_eq!(
        called(&app),
        vec![authenticate_line("GET", "Bearer sk-header", EMPTY_DATA)]
    );
}

#[tokio::test]
async fn without_a_master_key_the_cookie_is_ignored() {
    let mut app = state(vec![oauth_server(SERVER)], FakeAuth::default());
    app.master_key = None;
    let cookie = login_cookie_header();
    let request = snapshot(AUTHORIZE, &[("cookie", cookie.as_str())]);
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert_eq!(called(&app), vec![authenticate_line("GET", "", EMPTY_DATA)]);
}

#[tokio::test]
async fn a_cookie_with_a_bad_signature_is_ignored() {
    let app = state(vec![oauth_server(SERVER)], FakeAuth::default());
    let claims = format!(r#"{{"key":"{COOKIE_KEY}","login_method":"sso"}}"#);
    let cookie = sign(&json(&claims), "sk-other-master", Algorithm::HS256);
    let header = format!("token={cookie}");
    let request = snapshot(AUTHORIZE, &[("cookie", header.as_str())]);
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert_eq!(called(&app), vec![authenticate_line("GET", "", EMPTY_DATA)]);
}

#[tokio::test]
async fn an_authorize_request_to_a_delegating_server_is_anonymous() {
    let app = state(vec![delegate_server(SERVER)], FakeAuth::default());
    let request = snapshot(AUTHORIZE, &[]);
    let auth = route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert!(called(&app).is_empty());
    assert_anonymous(&auth);
}

#[tokio::test]
async fn an_authorization_code_token_grant_is_anonymous() {
    let app = state(vec![delegate_server(SERVER)], FakeAuth::default());
    let request = form_snapshot(TOKEN);
    let body = b"grant_type=authorization_code&code=abc";
    let auth = route_auth(&app, &request, body, SERVER).await.unwrap();
    assert!(called(&app).is_empty());
    assert_anonymous(&auth);
}

#[tokio::test]
async fn the_token_route_test_ignores_case_and_a_trailing_slash() {
    let app = state(vec![delegate_server(SERVER)], FakeAuth::default());
    let path = "/v1/mcp/server/oauth/test-oauth-1/TOKEN/";
    let request = form_snapshot(path);
    let body = b"grant_type=authorization_code";
    let auth = route_auth(&app, &request, body, SERVER).await.unwrap();
    assert!(called(&app).is_empty());
    assert_anonymous(&auth);
}

#[rstest]
#[case("grant_type=refresh_token&refresh_token=rt")]
#[case("grant_type=client_credentials")]
#[case("")]
#[tokio::test]
async fn a_token_grant_other_than_authorization_code_authenticates(#[case] body: &str) {
    let app = state(vec![delegate_server(SERVER)], FakeAuth::default());
    let request = form_snapshot(TOKEN);
    route_auth(&app, &request, body.as_bytes(), SERVER)
        .await
        .unwrap();
    let calls = called(&app);
    assert_eq!(calls.len(), 1, "{body}");
    assert!(calls[0].contains("api_key= "), "{body}");
}

#[rstest]
#[case(r#","auth_type":"true_passthrough","delegate_auth_to_upstream":true"#)]
#[case(r#","auth_type":"oauth_delegate","delegate_auth_to_upstream":true"#)]
#[case(r#","auth_type":"oauth2""#)]
#[case(
    r#","auth_type":"oauth2","delegate_auth_to_upstream":true,"oauth2_flow":"client_credentials""#
)]
#[tokio::test]
async fn a_server_outside_the_anonymous_arm_authenticates(#[case] extra: &str) {
    let app = state(vec![server(SERVER, extra)], FakeAuth::default());
    let request = snapshot(AUTHORIZE, &[]);
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert_eq!(called(&app).len(), 1);
}

#[tokio::test]
async fn an_unknown_server_authenticates() {
    let app = state(Vec::new(), FakeAuth::default());
    let request = snapshot(AUTHORIZE, &[]);
    route_auth(&app, &request, b"", SERVER).await.unwrap();
    assert_eq!(called(&app), vec![authenticate_line("GET", "", EMPTY_DATA)]);
}

#[tokio::test]
async fn a_server_found_by_name_delegates_like_one_found_by_id() {
    let extra = r#","auth_type":"oauth2","delegate_auth_to_upstream":true"#;
    let configured = server_named("real-id", "by-name", extra);
    let app = state(vec![configured], FakeAuth::default());
    let request = snapshot("/v1/mcp/server/oauth/by-name/authorize", &[]);
    let auth = route_auth(&app, &request, b"", "by-name").await.unwrap();
    assert!(called(&app).is_empty());
    assert_anonymous(&auth);
}

#[tokio::test]
async fn the_body_and_path_parameters_reach_the_auth_port() {
    let app = state(vec![oauth_server(SERVER)], FakeAuth::default());
    let request = form_snapshot(&format!("{AUTHORIZE}?state=st&code_challenge=ch"));
    route_auth(&app, &request, b"response_type=code", SERVER)
        .await
        .unwrap();
    let calls = called(&app);
    assert!(calls[0].contains(r#""response_type":"code""#));
    assert!(calls[0].contains(r#""server_id":"test-oauth-1""#));
    assert!(calls[0].contains(r#""state":"st""#));
    assert!(calls[0].contains(r#""code_challenge":"ch""#));
}

#[tokio::test]
async fn an_auth_failure_is_returned_unchanged() {
    let failure = AuthFailure::Http {
        detail: "Authentication Error, no api key passed in.".to_owned(),
        param: None,
        status_code: 401,
        invalid_virtual_key: false,
    };
    let auth = FakeAuth::default().with_failure(failure.clone());
    let app = state(vec![oauth_server(SERVER)], auth);
    let request = snapshot(AUTHORIZE, &[]);
    let Err(error) = route_auth(&app, &request, b"", SERVER).await else {
        panic!("the auth failure is returned");
    };
    let OauthRouteError::Auth(returned) = error else {
        panic!("the error is the auth failure");
    };
    assert_eq!(*returned, failure);
}
