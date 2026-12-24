#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{protected_root, router};
use crate::app::mcp::mount_public;
use crate::app::mcp::state::McpState;
use crate::routes::mcp_byok_oauth::tests::{FORM_TYPE, VERIFIER, record};
use crate::routes::tests::state_for;

const HOST: &str = "proxy.example.test";
const GATEWAY_SERVER: &str = r#"{"github": {"url": "https://mcp.example.test/mcp", "transport": "http", "auth_type": "oauth2", "oauth2_flow": "authorization_code"}}"#;

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn keyed() -> Config {
    config("general_settings:\n  master_key: sk-master\n")
}

async fn send(app: Router, method: Method, path: &str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
        .body(Body::empty())
        .unwrap();
    app.oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn mounted(loaded: &Config) -> Router {
    let state = state_for(loaded);
    let servers: JsonValue = serde_json::from_str(GATEWAY_SERVER).unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    router(&McpState::shared(&state), &state)
}

#[rstest]
#[case::bare_authorization_server(Method::GET, "/.well-known/oauth-authorization-server")]
#[case::byok_issuer(Method::GET, "/.well-known/oauth-authorization-server/v1/mcp/oauth")]
#[case::byok_resource(Method::GET, "/v1/mcp/oauth/protected-resource")]
#[case::byok_token(Method::POST, "/v1/mcp/oauth/token")]
#[case::root_resource(Method::GET, "/.well-known/oauth-protected-resource")]
#[case::aggregate_resource(Method::GET, "/.well-known/oauth-protected-resource/mcp")]
#[case::aggregate_server(Method::GET, "/.well-known/oauth-authorization-server/mcp")]
#[case::named_standard(Method::GET, "/.well-known/oauth-protected-resource/mcp/github")]
#[case::named_legacy(Method::GET, "/.well-known/oauth-protected-resource/github/mcp")]
#[tokio::test]
async fn every_merged_path_answers_without_a_key(#[case] method: Method, #[case] path: &str) {
    let response = send(mounted(&keyed()).await, method, path).await;
    assert_ne!(response.status(), StatusCode::NOT_FOUND, "{path}");
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
}

#[tokio::test]
async fn the_bare_authorization_server_path_answers_the_byok_document() {
    let state = state_for(&keyed());
    let app = mount_public(Router::new(), &state);
    let response = send(app, Method::GET, "/.well-known/oauth-authorization-server").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    assert!(
        body.contains(r#""issuer":"http://proxy.example.test","#),
        "{body}"
    );
    assert!(
        body.contains(
            r#""authorization_endpoint":"http://proxy.example.test/v1/mcp/oauth/authorize""#
        ),
        "{body}"
    );
    assert!(!body.contains("registration_endpoint"), "{body}");
}

#[tokio::test]
async fn a_root_prefix_gets_its_own_byok_issuer_path() {
    let loaded = config("general_settings:\n  SERVER_ROOT_PATHS: /team-a\n");
    let path = "/.well-known/oauth-authorization-server/team-a/v1/mcp/oauth";
    let response = send(mounted(&loaded).await, Method::GET, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    assert!(
        body.contains(r#""issuer":"http://proxy.example.test/team-a/v1/mcp/oauth""#),
        "{body}"
    );
}

#[rstest]
#[case::byok_issuer("/.well-known/oauth-authorization-server/api/v1/mcp/oauth")]
#[case::aggregate_resource("/.well-known/oauth-protected-resource/api/mcp")]
#[case::aggregate_server("/.well-known/oauth-authorization-server/api/mcp")]
#[tokio::test]
async fn the_root_suffix_moves_both_routers_paths(#[case] path: &str) {
    let loaded = config("general_settings:\n  SERVER_ROOT_PATH: /api\n");
    let app = mounted(&loaded).await;
    let suffixed = send(app.clone(), Method::GET, path).await;
    assert_eq!(suffixed.status(), StatusCode::OK, "{path}");
    let bare = path.replacen("/api", "", 1);
    let unsuffixed = send(app, Method::GET, &bare).await;
    assert_eq!(unsuffixed.status(), StatusCode::NOT_FOUND, "{bare}");
}

#[tokio::test]
async fn the_token_route_redeems_a_code_the_consent_store_holds() {
    let state = state_for(&keyed());
    let app = mount_public(Router::new(), &state);
    McpState::shared(&state)
        .byok_codes
        .insert("code-1".to_owned(), record());
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/mcp/oauth/token")
        .header(header::CONTENT_TYPE, FORM_TYPE)
        .body(Body::from(format!(
            "grant_type=authorization_code&code=code-1&code_verifier={VERIFIER}"
        )))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    assert!(body.contains(r#""token_type":"bearer""#), "{body}");
    assert_eq!(McpState::shared(&state).byok_codes.count(), 0);
}

#[tokio::test]
async fn merge_issuers_sees_jwt_issuer_first() {
    let lookup = BTreeMap::from([(
        "JWT_ISSUER".to_owned(),
        "https://env.example.test".to_owned(),
    )]);
    let yaml = "general_settings:\n  litellm_jwtauth:\n    issuers:\n      - {issuer: https://configured.example.test, audience: litellm}\n      - {issuer: https://env.example.test, audience: litellm}\n";
    let loaded = ConfigLoader { lookup }.load(yaml).unwrap();
    let state = state_for(&loaded);
    let root = protected_root(&McpState::shared(&state), &state, "");
    assert_eq!(
        root.gateway.jwt_issuers,
        [
            "https://env.example.test",
            "https://configured.example.test"
        ]
    );
}

#[tokio::test]
async fn the_token_exchange_gates_follow_the_config() {
    let loaded = config(
        "general_settings:\n  enable_jwt_auth: true\n  litellm_jwtauth:\n    virtual_key_claim_field: key\n",
    );
    let state = state_for(&loaded);
    let gates = protected_root(&McpState::shared(&state), &state, "")
        .gateway
        .token_exchange;
    assert!(gates.jwt_auth_enabled.0);
    assert!(!gates.has_database.0);
    assert!(gates.maps_jwts_to_virtual_keys.0);
    let plain = state_for(&keyed());
    let defaults = protected_root(&McpState::shared(&plain), &plain, "")
        .gateway
        .token_exchange;
    assert!(!defaults.jwt_auth_enabled.0);
    assert!(!defaults.maps_jwts_to_virtual_keys.0);
}
