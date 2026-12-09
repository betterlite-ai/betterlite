#![cfg(test)]

pub(crate) mod support;

use axum::http::StatusCode;

use crate::mcp::dcr_flows::tests::testing::{SERVER, oauth_server, server_named};
use crate::mcp::oauth_root::AUTHORIZATION_SERVER_PATH;
use crate::mcp::oauth_root::{server_by_name_or_id, single_oauth2_server};

use self::support::{FakeAuth, FakeFlows, call, fixture, get, no_signer, registry, root};

fn uri(suffix: &str) -> String {
    format!("{AUTHORIZATION_SERVER_PATH}{suffix}")
}

#[tokio::test]
async fn the_bare_authorization_server_path_is_not_registered() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, get(AUTHORIZATION_SERVER_PATH)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_three_named_documents_are_served() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let named = call(&app.router, get(&uri(&format!("/{SERVER}")))).await;
    let standard = call(&app.router, get(&uri(&format!("/mcp/{SERVER}")))).await;
    let legacy = call(&app.router, get(&uri(&format!("/{SERVER}/mcp")))).await;
    assert_eq!(named.status, StatusCode::OK);
    assert_eq!(standard.status, StatusCode::OK);
    assert_eq!(legacy.status, StatusCode::OK);
}

#[tokio::test]
async fn the_configured_suffix_prefixes_the_discovery_routes() {
    let mut oauth_root = root(
        FakeFlows::new(),
        no_signer(),
        FakeAuth::allowing(),
        vec![oauth_server("")],
    );
    oauth_root.well_known_suffix = "/mcp-root".to_owned();
    let app = oauth_root.router();
    let suffixed = call(&app, get(&uri("/mcp-root/test-oauth-1"))).await;
    let plain = call(&app, get(&uri("/test-oauth-1"))).await;
    assert_eq!(suffixed.status, StatusCode::OK);
    assert_eq!(plain.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_server_lookup_prefers_the_name_over_the_id() {
    let by_name = server_named("server-id-1", "shared", "");
    let by_id = server_named("shared", "other", "");
    let servers = registry(vec![by_id, by_name]);
    let found = server_by_name_or_id(&servers, "shared", None)
        .await
        .expect("the name matches first");
    assert_eq!(found.fields.server_id, "server-id-1");
}

#[tokio::test]
async fn the_server_lookup_falls_back_to_the_id() {
    let servers = registry(vec![server_named("server-id-1", "shared", "")]);
    let found = server_by_name_or_id(&servers, "server-id-1", None)
        .await
        .expect("the id matches");
    assert_eq!(found.fields.server_id, "server-id-1");
}

#[tokio::test]
async fn the_root_resolution_needs_exactly_one_oauth2_server() {
    let one = registry(vec![
        oauth_server(""),
        server_named("bearer-1", "bearer-1", r#","auth_type":"bearer_token""#),
    ]);
    let found = single_oauth2_server(&one, None)
        .await
        .expect("one oauth2 server resolves");
    assert_eq!(found.fields.server_id, SERVER);
    let two = registry(vec![
        oauth_server(""),
        server_named("oauth-2", "oauth-2", r#","auth_type":"oauth2""#),
    ]);
    assert!(single_oauth2_server(&two, None).await.is_none());
    assert!(
        single_oauth2_server(&registry(Vec::new()), None)
            .await
            .is_none()
    );
}
