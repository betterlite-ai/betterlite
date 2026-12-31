#![cfg(test)]

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_user_credentials::store::get_user_credential;
use betterlite_mcp::byok_consent::store::AuthCodeStore;
use betterlite_mcp::byok_token_exchange::ports::{AuthCodeLookup as _, AuthCodeRecord};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use tower::ServiceExt as _;
use url::Url;

use super::Codes;
use crate::app::mcp::mount_public;
use crate::app::mcp::oauth_routes::tests::configured;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const FORM: &str = "application/x-www-form-urlencoded";

#[derive(Serialize)]
struct Login {
    exp: i64,
    login_method: &'static str,
    user_id: &'static str,
}

async fn consent_code(routes: &Router) -> String {
    let login = Login {
        exp: 4_102_444_800,
        login_method: "sso",
        user_id: "amy",
    };
    let token = encode(
        &Header::new(Algorithm::HS256),
        &login,
        &EncodingKey::from_secret(b"sk-master"),
    )
    .unwrap();
    let form = format!(
        "redirect_uri=http://localhost:3000/return&code_challenge={CHALLENGE}&server_id=docs&api_key=sk-docs"
    );
    let request = Request::post("/v1/mcp/oauth/authorize")
        .header(header::COOKIE, format!("token={token}"))
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(form))
        .unwrap();
    let response = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    let redirect = Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    redirect
        .query_pairs()
        .find(|(name, _)| name == "code")
        .unwrap()
        .1
        .into_owned()
}

async fn redeem(routes: &Router, code: &str) -> Response {
    let form = format!("grant_type=authorization_code&code={code}&code_verifier={VERIFIER}");
    let request = Request::post("/v1/mcp/oauth/token")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(form))
        .unwrap();
    let response = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::PRAGMA], "no-cache");
    response
}

#[tokio::test]
async fn consent_code_works_once() {
    let state = state_for(&configured());
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    let grant = redeem(&routes, &code).await;
    assert_eq!(grant.status(), StatusCode::OK);
    let replay = redeem(&routes, &code).await;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(replay.into_body(), 512).await.unwrap();
    assert_eq!(&bytes[..], br#"{"error":"invalid_grant"}"#);
}

#[test]
fn purge_reaches_the_consent_store() {
    let store = Arc::new(AuthCodeStore::new());
    let codes = Codes(Arc::clone(&store));
    store.insert(
        "pending".to_owned(),
        AuthCodeRecord {
            api_key: SecretString::from("sk-key"),
            user_id: "amy".to_owned(),
            server_id: "docs".to_owned(),
            client_id: String::new(),
            redirect_uri: String::new(),
            code_challenge: CHALLENGE.to_owned(),
            expires_at: 20.0_f64,
        },
    );
    codes.purge_expired(20.0_f64);
    assert_eq!(codes.get("pending").unwrap().user_id, "amy");
    codes.purge_expired(21.0_f64);
    assert_eq!(store.count(), 0);
}

fn with_cache(db: &AgentDatabase) -> Arc<ServerState> {
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&configured(), Some(stores));
    let cache = &state.shared.mcp_registry.byok_credentials;
    cache.cache_byok_credential("amy", "docs", None);
    cache.cache_byok_credential("amy", "other", None);
    state
}

#[tokio::test]
async fn stored_key_evicts_cached_miss() {
    let db = AgentDatabase::start().await;
    let state = with_cache(&db);
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    let response = redeem(&routes, &code).await;
    assert_eq!(response.status(), StatusCode::OK);
    let cache = &state.shared.mcp_registry.byok_credentials;
    assert!(cache.get_cached_byok_credential("amy", "docs").is_none());
    assert!(cache.get_cached_byok_credential("amy", "other").is_some());
    let mcp = McpState::shared(&state);
    let credentials = &mcp.tokens.credentials;
    let client = credentials.stores.as_ref().unwrap().client();
    let publish = Arc::clone(&mcp.oauth.flows.0.dcr.store.publish);
    let rows = McpTableStore::new(Some(client), publish).unwrap();
    let stored = get_user_credential(&rows, &credentials.cipher, "amy", "docs")
        .await
        .unwrap();
    assert_eq!(stored.unwrap().expose_secret(), "sk-docs");
    db.close().await;
}

#[tokio::test]
async fn failed_store_keeps_cached_miss() {
    let db = AgentDatabase::start().await;
    let state = with_cache(&db);
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    db.store().pool.unwrap().close();
    let response = redeem(&routes, &code).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 512).await.unwrap();
    assert_eq!(&bytes[..], br#"{"error":"server_error"}"#);
    let cache = &state.shared.mcp_registry.byok_credentials;
    assert!(cache.get_cached_byok_credential("amy", "docs").is_some());
    db.close().await;
}
