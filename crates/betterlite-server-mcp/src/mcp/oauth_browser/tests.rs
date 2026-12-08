#![cfg(test)]

pub(crate) mod support;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde::Deserialize;

use self::support::{
    TestBrowser, get_request, header_text, post_form, post_json, response_as, send,
};
use super::{
    AUTHORIZE_COMPLETE_PATH, AUTHORIZE_FLOW_PATH, AUTHORIZE_MCP_SESSION_PATH, AUTHORIZE_PATH,
    CALLBACK_PATH, CLI_AUTH_PATH, REGISTER_PATH, SERVER_AUTHORIZE_PATH, SERVER_REGISTER_PATH,
};

const REDIRECT: &str = "redirect_uri=https%3A%2F%2Fclient.example.test%2Fcallback";

#[derive(Deserialize)]
struct CliAuthContract {
    contract_version: u8,
    issuer: String,
    token_endpoint: String,
    registration_endpoint: String,
}

#[derive(Deserialize)]
struct DummyClientBody {
    client_id: String,
    client_secret: String,
}

#[tokio::test]
async fn the_root_browser_paths_are_mounted() {
    let app = TestBrowser::default().router();
    let authorized = send(
        app.clone(),
        get_request(&format!("{AUTHORIZE_PATH}?{REDIRECT}")),
    )
    .await;
    assert_eq!(authorized.status(), StatusCode::NOT_FOUND);
    let session = send(
        app.clone(),
        get_request(&format!(
            "{AUTHORIZE_MCP_SESSION_PATH}?{REDIRECT}&client_id=c"
        )),
    )
    .await;
    assert_eq!(session.status(), StatusCode::BAD_REQUEST);
    let callback = send(app.clone(), get_request(CALLBACK_PATH)).await;
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    let flow = send(
        app.clone(),
        get_request(&format!("{AUTHORIZE_FLOW_PATH}?flow=h")),
    )
    .await;
    assert_eq!(flow.status(), StatusCode::BAD_REQUEST);
    let complete = send(app.clone(), post_form(AUTHORIZE_COMPLETE_PATH, "")).await;
    assert_eq!(complete.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let register = send(app, post_json(REGISTER_PATH, "{}")).await;
    assert_eq!(register.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_named_server_paths_are_mounted() {
    let app = TestBrowser::default().router();
    let authorized = send(
        app.clone(),
        get_request(&format!("/unknown/authorize?{REDIRECT}")),
    )
    .await;
    assert_eq!(authorized.status(), StatusCode::NOT_FOUND);
    let registered = send(app, post_json("/unknown/register", "{}")).await;
    assert_eq!(registered.status(), StatusCode::OK);
    let body: DummyClientBody = response_as(registered).await;
    assert_eq!(body.client_id, "unknown");
    assert_eq!(body.client_secret, "dummy");
}

#[test]
fn the_paths_name_the_litellm_routes() {
    assert_eq!(CALLBACK_PATH, "/callback");
    assert_eq!(AUTHORIZE_MCP_SESSION_PATH, "/authorize/mcp-session");
    assert_eq!(AUTHORIZE_PATH, "/authorize");
    assert_eq!(SERVER_AUTHORIZE_PATH, "/{mcp_server_name}/authorize");
    assert_eq!(REGISTER_PATH, "/register");
    assert_eq!(SERVER_REGISTER_PATH, "/{mcp_server_name}/register");
    assert_eq!(AUTHORIZE_FLOW_PATH, "/authorize/flow");
    assert_eq!(AUTHORIZE_COMPLETE_PATH, "/authorize/complete");
    assert_eq!(CLI_AUTH_PATH, "/.well-known/litellm-cli-auth");
}

#[tokio::test]
async fn the_cli_auth_contract_is_served_with_no_cache_headers() {
    let response = send(TestBrowser::default().router(), get_request(CLI_AUTH_PATH)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "cache-control"), "no-store");
    assert_eq!(header_text(&response, "pragma"), "no-cache");
    let contract: CliAuthContract = response_as(response).await;
    assert_eq!(contract.contract_version, 1);
    assert_eq!(contract.issuer, "http://proxy.example.test");
    assert_eq!(contract.token_endpoint, "http://proxy.example.test/token");
    assert_eq!(
        contract.registration_endpoint,
        "http://proxy.example.test/register"
    );
}

#[tokio::test]
async fn a_wrong_method_on_a_browser_route_is_not_an_alias() {
    let response = send(
        TestBrowser::default().router(),
        post_form(AUTHORIZE_PATH, ""),
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn the_router_merges_with_every_peer_browser_router() {
    let peers = Router::new()
        .route("/token", post(|| async { StatusCode::NO_CONTENT }))
        .route("/revoke", post(|| async { StatusCode::NO_CONTENT }))
        .route("/introspect", post(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/.well-known/oauth-authorization-server",
            get(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/v1/mcp/server/oauth/{server_id}/authorize",
            get(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/v1/mcp/server/oauth/{server_id}/token",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/v1/mcp/server/oauth/{server_id}/register",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/v1/mcp/server/oauth/{server_id}/revoke",
            post(|| async { StatusCode::NO_CONTENT }),
        );
    let app = TestBrowser::default().router().merge(peers);
    let response = send(app, get_request("/.well-known/oauth-authorization-server")).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}
