#![cfg(test)]

pub(crate) mod testing;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_openapi::document_builder::build_document;
use rstest::rstest;

use self::testing::{
    FakeAuth, FakeFlows, FakeSessions, LookupError, get, post_form, registry, routes, send, server,
};
use super::{AUTHORIZE_PATH, DOCUMENTED_IN_OPENAPI, OauthRouteError, REGISTER_PATH, TOKEN_PATH};
use crate::app::edge::openapi::document_inputs;

fn authorize_uri(server_id: &str) -> String {
    format!(
        "/v1/mcp/server/oauth/{server_id}/authorize?redirect_uri=https%3A%2F%2Fclient.example.test%2Fcallback"
    )
}

fn token_uri(server_id: &str) -> String {
    format!("/v1/mcp/server/oauth/{server_id}/token")
}

fn register_uri(server_id: &str) -> String {
    format!("/v1/mcp/server/oauth/{server_id}/register")
}

fn configured_server() -> MCPServer {
    server(
        "test-oauth-1",
        r#","auth_type":"oauth2","client_id":"client-stored""#,
    )
}

fn mounted() -> Router {
    routes(
        FakeFlows::default(),
        FakeAuth::default(),
        FakeSessions {
            server: Some(configured_server()),
            forbidden: false,
        },
        registry(vec![configured_server()]),
    )
    .router()
}

#[tokio::test]
async fn the_three_browser_routes_are_mounted() {
    let app = mounted();
    let authorized = send(app.clone(), get(&authorize_uri("test-oauth-1"))).await;
    assert_eq!(authorized.status(), StatusCode::OK);
    let tokened = send(
        app.clone(),
        post_form(
            &token_uri("test-oauth-1"),
            &[],
            "grant_type=authorization_code&code=abc&client_id=client-1",
        ),
    )
    .await;
    assert_eq!(tokened.status(), StatusCode::OK);
    let registered = send(app, post_form(&register_uri("test-oauth-1"), &[], "")).await;
    assert_eq!(registered.status(), StatusCode::OK);
}

#[test]
fn the_paths_name_the_server_id_parameter() {
    assert_eq!(AUTHORIZE_PATH, "/v1/mcp/server/oauth/{server_id}/authorize");
    assert_eq!(TOKEN_PATH, "/v1/mcp/server/oauth/{server_id}/token");
    assert_eq!(REGISTER_PATH, "/v1/mcp/server/oauth/{server_id}/register");
}

#[rstest]
#[case("/mcp/v1/mcp/server/oauth/test-oauth-1/authorize?redirect_uri=x")]
#[case("/openai/v1/mcp/server/oauth/test-oauth-1/authorize?redirect_uri=x")]
#[case("/v1/mcp/server/oauth/test-oauth-1/authorize/?redirect_uri=x")]
#[case("/v1/mcp/server/oauth/test-oauth-1/authorize/callback?redirect_uri=x")]
#[case("/v1/mcp/oauth/test-oauth-1/authorize?redirect_uri=x")]
#[tokio::test]
async fn no_alias_reaches_the_routes(#[case] uri: &str) {
    let response = send(mounted(), get(uri)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
}

#[tokio::test]
async fn a_wrong_method_on_a_route_is_not_an_alias() {
    let app = mounted();
    let response = send(app, post_form(&authorize_uri("test-oauth-1"), &[], "")).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[test]
fn the_routes_are_undocumented_in_the_schema() {
    assert!(!DOCUMENTED_IN_OPENAPI);
}

#[test]
fn a_principal_that_cannot_be_built_is_a_500() {
    let error = OauthRouteError::<LookupError>::Anonymous(AuthError::NonStringApiKey);
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case(AUTHORIZE_PATH)]
#[case(TOKEN_PATH)]
#[case(REGISTER_PATH)]
fn a_browser_route_stays_out_of_the_openapi_document(#[case] path: &str) {
    let inputs = document_inputs("", "0.0.0-test");
    let document = build_document(&inputs);
    let rendered = serde_json::to_string(&document).expect("the OpenAPI document serializes");
    assert!(!rendered.contains(path), "{path}");
}
