#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use super::register_client_with_server;
use crate::mcp::dcr_flows::tests::testing::{
    CALLBACK, FakeHttp, FakeStore, Fixture, PROXY_BASE, SERVER, client_redirect_uris, fixture,
    json, oauth_server, register_args, request, server, server_row,
};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowError, FlowReply};

const AUTH_URL: &str = "https://idp.example.test/authorize";
const REG_URL: &str = "https://idp.example.test/register";
const DUMMY: &str = r#"{"client_id":"client-fallback","client_secret":"dummy","redirect_uris":["https://proxy.example.test/callback"]}"#;
const STALE_ROW: &str =
    r#"{"client_id":"row-client","redirect_uris":["https://old.example.test/callback"]}"#;
const CURRENT_ROW: &str =
    r#"{"client_id":"row-client","redirect_uris":["https://proxy.example.test/callback"]}"#;

fn discovered() -> MCPServer {
    oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}""#
    ))
}

fn relay_server() -> MCPServer {
    server(
        SERVER,
        &format!(
            r#","auth_type":"true_passthrough","dcr_bridge":true,"authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}""#
        ),
    )
}

fn reply_json(reply: &FlowReply) -> Json {
    let FlowBody::Json(value) = &reply.body else {
        panic!("the register reply is JSON");
    };
    value.clone()
}

async fn register(flows: &Fixture, server: &MCPServer) -> Result<FlowReply, FlowError> {
    register_with(flows, server, false, None).await
}

async fn register_with(
    flows: &Fixture,
    server: &MCPServer,
    persist_credentials: bool,
    client_redirect_uris: Option<&[String]>,
) -> Result<FlowReply, FlowError> {
    let request = request();
    let mut args = register_args(&request, server);
    args.persist_credentials = persist_credentials;
    args.client_redirect_uris = client_redirect_uris;
    register_client_with_server(flows, args, PROXY_BASE).await
}

#[tokio::test]
async fn register_rejects_a_non_oauth2_server() {
    let server = server(SERVER, r#","auth_type":"api_key""#);
    let flows = fixture();
    let error = register(&flows, &server).await.unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        json(
            r#"{"error":"server_not_oauth2","message":"MCP server 'test-oauth-1' does not use OAuth (auth_type=MCPAuth.api_key). This server does not support the authorization-code flow; it has no client_id, authorize, token, or registration endpoint. Access is controlled by the server's configured auth_type and access groups"}"#
        )
    );
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn register_returns_the_dummy_for_a_server_with_a_client_id() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"configured-client""#
    ));
    let flows = fixture();
    let reply = register(&flows, &server).await.unwrap();
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply_json(&reply), json(DUMMY));
    assert!(flows.store.calls.entries().is_empty());
    assert!(flows.join.calls.entries().is_empty());
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn register_returns_the_dummy_when_the_registration_url_is_empty() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"","client_id":"configured-client""#
    ));
    let flows = fixture();
    let reply = register_with(&flows, &server, true, None).await.unwrap();
    assert_eq!(reply_json(&reply), json(DUMMY));
    assert!(flows.store.calls.entries().is_empty());
}

#[tokio::test]
async fn register_uses_the_server_name_when_the_fallback_is_empty() {
    let server = server(
        SERVER,
        &format!(
            r#","server_name":"Display Name","auth_type":"oauth2","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"configured-client""#
        ),
    );
    let flows = fixture();
    let request = request();
    let mut args = register_args(&request, &server);
    args.fallback_client_id = "";
    let reply = register_client_with_server(&flows, args, PROXY_BASE)
        .await
        .unwrap();
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"Display Name","client_secret":"dummy","redirect_uris":["https://proxy.example.test/callback"]}"#
        )
    );
}

#[tokio::test]
async fn register_answers_null_when_neither_client_id_source_is_set() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"configured-client""#
    ));
    let flows = fixture();
    let request = request();
    let mut args = register_args(&request, &server);
    args.fallback_client_id = "";
    let reply = register_client_with_server(&flows, args, PROXY_BASE)
        .await
        .unwrap();
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":null,"client_secret":"dummy","redirect_uris":["https://proxy.example.test/callback"]}"#
        )
    );
}

#[tokio::test]
async fn register_echoes_the_client_redirect_uris_in_the_dummy() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"configured-client""#
    ));
    let flows = fixture();
    let uris = client_redirect_uris(&["https://client.example.test/cb"]);
    let reply = register_with(&flows, &server, false, Some(&uris))
        .await
        .unwrap();
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"client-fallback","client_secret":"dummy","redirect_uris":["https://client.example.test/cb"]}"#
        )
    );
}

#[tokio::test]
async fn register_goes_on_when_the_persisted_client_is_stale() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"hydrated-client""#
    ));
    let mut flows = fixture();
    flows.store = FakeStore::default().with_row(server_row(SERVER, Some(STALE_ROW)));
    flows.http = FakeHttp::default().with_body(r#"{"client_id":"upstream-client"}"#);
    let reply = register_with(&flows, &server, true, None).await.unwrap();
    assert_eq!(
        reply_json(&reply),
        json(r#"{"client_id":"upstream-client"}"#)
    );
    assert_eq!(flows.http.calls.entries().len(), 1);
    let updates = flows.store.recorded_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(
        updates[0].credentials.client_id,
        Some(Some("upstream-client".to_owned()))
    );
}

#[tokio::test]
async fn register_returns_the_dummy_when_a_persisted_client_is_reused() {
    let server = discovered();
    let mut flows = fixture();
    flows.store = FakeStore::default().with_row(server_row(SERVER, Some(CURRENT_ROW)));
    flows.http = FakeHttp::default().with_body(r#"{"client_id":"upstream-client"}"#);
    let reply = register_with(&flows, &server, true, None).await.unwrap();
    assert_eq!(reply_json(&reply), json(DUMMY));
    assert!(flows.http.calls.entries().is_empty());
    assert_eq!(flows.store.recorded_refreshes(), vec![SERVER.to_owned()]);
}

#[tokio::test]
async fn register_requires_an_authorization_url() {
    let server = server(
        SERVER,
        &format!(r#","auth_type":"true_passthrough","registration_url":"{REG_URL}""#),
    );
    let flows = fixture();
    let error = register(&flows, &server).await.unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text(
            "MCP server authorization url is not configured. OAuth endpoint discovery against the configured server url did not resolve it; the url may be misconfigured. Check the proxy logs for 'MCP OAuth' warnings from server load, verify the server url, or set Authorization URL and Token URL manually, or set Issuer to discover them from the identity provider (RFC 8414)."
                .to_owned()
        )
    );
    assert_eq!(flows.join.calls.entries(), vec![format!("join {SERVER}")]);
}

#[tokio::test]
async fn register_returns_the_dummy_without_a_registration_url() {
    let server = oauth_server(&format!(r#","authorization_url":"{AUTH_URL}""#));
    let flows = fixture();
    let reply = register(&flows, &server).await.unwrap();
    assert_eq!(reply_json(&reply), json(DUMMY));
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn register_requires_redirect_uris_for_a_bridge_relay() {
    let server = relay_server();
    let flows = fixture();
    let error = register(&flows, &server).await.unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("redirect_uris is required to register a client with this server".to_owned())
    );
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn register_posts_relay_defaults() {
    let server = relay_server();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(
        r#"{"client_id":"upstream-client","redirect_uris":["https://client.example.test/cb"]}"#,
    );
    let uris = client_redirect_uris(&["https://client.example.test/cb"]);
    let reply = register_with(&flows, &server, false, Some(&uris))
        .await
        .unwrap();
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REG_URL} {{"client_name":"client-app","redirect_uris":["https://client.example.test/cb"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}}"#
        )]
    );
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"upstream-client","redirect_uris":["https://client.example.test/cb"]}"#
        )
    );
}

#[tokio::test]
async fn register_posts_callback_defaults_for_a_non_relay() {
    let server = discovered();
    let mut flows = fixture();
    flows.http =
        FakeHttp::default().with_body(r#"{"client_id":"upstream-client","redirect_uris":["https://proxy.example.test/callback"]}"#);
    let reply = register(&flows, &server).await.unwrap();
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REG_URL} {{"client_name":"client-app","redirect_uris":["https://proxy.example.test/callback"],"grant_types":[],"response_types":[],"token_endpoint_auth_method":""}}"#
        )]
    );
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"upstream-client","redirect_uris":["https://proxy.example.test/callback"]}"#
        )
    );
}

#[tokio::test]
async fn register_keeps_the_given_values() {
    let server = discovered();
    let mut flows = fixture();
    flows.http =
        FakeHttp::default().with_body(r#"{"client_id":"upstream-client","grant_types":["token"]}"#);
    let request = request();
    let grant_types = [serde_json::json!("token")];
    let response_types = [serde_json::json!("code")];
    let mut args = register_args(&request, &server);
    args.grant_types = Some(&grant_types);
    args.response_types = Some(&response_types);
    args.token_endpoint_auth_method = Some("client_secret_basic");
    register_client_with_server(&flows, args, PROXY_BASE)
        .await
        .unwrap();
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REG_URL} {{"client_name":"client-app","redirect_uris":["https://proxy.example.test/callback"],"grant_types":["token"],"response_types":["code"],"token_endpoint_auth_method":"client_secret_basic"}}"#
        )]
    );
}

#[tokio::test]
async fn register_rewrites_client_facing_redirect_uris_for_a_non_relay() {
    let server = discovered();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(
        r#"{"client_id":"upstream-client","redirect_uris":["https://proxy.example.test/callback"],"token":"kept"}"#,
    );
    let uris = client_redirect_uris(&["https://client.example.test/cb"]);
    let reply = register_with(&flows, &server, false, Some(&uris))
        .await
        .unwrap();
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"upstream-client","redirect_uris":["https://client.example.test/cb"],"token":"kept"}"#
        )
    );
}

#[tokio::test]
async fn register_skips_the_rewrite_for_a_non_object_body() {
    let server = discovered();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body("[1,2]");
    let uris = client_redirect_uris(&["https://client.example.test/cb"]);
    let reply = register_with(&flows, &server, false, Some(&uris))
        .await
        .unwrap();
    assert_eq!(reply_json(&reply), json("[1,2]"));
}

#[tokio::test]
async fn register_answers_502_for_a_non_json_body() {
    let server = discovered();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body("not json");
    let error = register(&flows, &server).await.unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        error.detail,
        Json::Text("MCP upstream registration endpoint returned an invalid response".to_owned())
    );
}

#[tokio::test]
async fn register_persists_before_rewriting_the_body() {
    let server = discovered();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(
        r#"{"client_id":"upstream-client","redirect_uris":["https://proxy.example.test/callback"]}"#,
    );
    let uris = client_redirect_uris(&["https://client.example.test/cb"]);
    let reply = register_with(&flows, &server, true, Some(&uris))
        .await
        .unwrap();
    let updates = flows.store.recorded_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(
        updates[0].credentials.client_id,
        Some(Some("upstream-client".to_owned()))
    );
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"upstream-client","redirect_uris":["https://client.example.test/cb"]}"#
        )
    );
}

#[tokio::test]
async fn register_returns_the_dummy_when_persistence_reuses_the_store() {
    let server = discovered();
    let mut flows = fixture();
    flows.store = FakeStore::default().with_row_after_first(server_row(SERVER, Some(CURRENT_ROW)));
    flows.http = FakeHttp::default().with_body(r#"{"client_id":"upstream-client"}"#);
    let reply = register_with(&flows, &server, true, None).await.unwrap();
    assert_eq!(reply_json(&reply), json(DUMMY));
    assert!(flows.store.recorded_updates().is_empty());
    assert_eq!(flows.store.recorded_refreshes(), vec![SERVER.to_owned()]);
}

#[tokio::test]
async fn register_runs_persistence_only_when_enabled() {
    let server = discovered();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(r#"{"client_id":"upstream-client"}"#);
    let reply = register(&flows, &server).await.unwrap();
    assert_eq!(
        reply_json(&reply),
        json(r#"{"client_id":"upstream-client"}"#)
    );
    assert!(flows.store.recorded_updates().is_empty());
    assert!(flows.store.recorded_upserts().is_empty());
}

#[tokio::test]
async fn register_treats_an_empty_client_id_as_absent() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"""#
    ));
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(r#"{"client_id":"upstream-client"}"#);
    let reply = register(&flows, &server).await.unwrap();
    assert_eq!(
        reply_json(&reply),
        json(r#"{"client_id":"upstream-client"}"#)
    );
    assert_eq!(flows.http.calls.entries().len(), 1);
}

#[tokio::test]
async fn register_keeps_an_upstream_redirect_uris_without_client_uris() {
    let server = discovered();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(
        r#"{"client_id":"upstream-client","redirect_uris":["https://idp.example.test/other"]}"#,
    );
    let reply = register(&flows, &server).await.unwrap();
    assert_eq!(
        reply_json(&reply),
        json(
            r#"{"client_id":"upstream-client","redirect_uris":["https://idp.example.test/other"]}"#
        )
    );
}

#[tokio::test]
async fn register_falls_back_to_the_callback_for_empty_client_uris() {
    let server = oauth_server(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REG_URL}","client_id":"configured-client""#
    ));
    let flows = fixture();
    let empty: Vec<String> = Vec::new();
    let reply = register_with(&flows, &server, false, Some(&empty))
        .await
        .unwrap();
    assert_eq!(reply_json(&reply), json(DUMMY));
}

#[tokio::test]
async fn register_treats_empty_given_values_as_absent_for_a_relay() {
    let server = relay_server();
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(r#"{"client_id":"upstream-client"}"#);
    let request = request();
    let uris = client_redirect_uris(&["https://client.example.test/cb"]);
    let empty: Vec<_> = Vec::new();
    let mut args = register_args(&request, &server);
    args.client_redirect_uris = Some(&uris);
    args.grant_types = Some(&empty);
    args.response_types = Some(&empty);
    args.token_endpoint_auth_method = Some("");
    register_client_with_server(&flows, args, PROXY_BASE)
        .await
        .unwrap();
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REG_URL} {{"client_name":"client-app","redirect_uris":["https://client.example.test/cb"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}}"#
        )]
    );
}
