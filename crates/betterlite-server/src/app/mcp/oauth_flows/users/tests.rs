#![cfg(test)]

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use aws_lc_rs::hmac;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::{
    oauth_identity_binding::{EnforceCall, UserCredentialStore as _},
    server_record::MCPServer,
};
use betterlite_server_mcp::mcp::{
    auth_flows::{
        BridgeMint as _, IdentityBinding as _, StoredToken, TokenWrite, UserAccess as _,
        UserTokenStore as _,
    },
    oauth_routes::ports::RequestParts,
};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use secrecy::SecretString;
use std::sync::Arc;

const DOCS: &str = r#"{"server_id":"docs","name":"Docs","transport":"http"}"#;

#[tokio::test]
async fn session_requires_a_signed_ui_cookie_and_gateway_keys_are_checked_separately() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("master"));
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let users = &mcp.oauth.flows.0.auth.users;
    let mut request = RequestParts {
        method: "GET".to_owned(),
        uri: "/authorize".parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    assert_eq!(users.session_user_id(&request).await, None);
    assert!(!users.uses_gateway_credential(&request).await);
    let head = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload =
        URL_SAFE_NO_PAD.encode(r#"{"login_method":"sso","user_id":"amy","exp":4102444800}"#);
    let input = format!("{head}.{payload}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"master");
    let signature = URL_SAFE_NO_PAD.encode(hmac::sign(&key, input.as_bytes()).as_ref());
    let cookie = HeaderValue::from_str(&format!("token={input}.{signature}")).unwrap();
    request.headers.insert(header::COOKIE, cookie);
    assert_eq!(
        users.session_user_id(&request).await.as_deref(),
        Some("amy")
    );
    request.headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-unknown"),
    );
    assert!(users.uses_gateway_credential(&request).await);
    assert_eq!(
        users.authorize_credential_user(&request, "docs").await,
        None
    );
    assert_eq!(users.extract_user_id(&request).await, None);
    assert!(
        !users
            .can_store_credential(&request, Some("amy"), "docs")
            .await
    );
    assert_eq!(
        users
            .user_can_reach("amy", "docs")
            .await
            .unwrap_err()
            .status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn binding_requires_identity_before_any_store() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let auth = &mcp.oauth.flows.0.auth;
    let mut server: MCPServer = serde_json::from_str(DOCS).unwrap();
    server.fields.oauth_identity_binding = Some(
        serde_json::from_str(r#"{"issuer":"https://idp","audiences":["docs"],"mode":"enforce"}"#)
            .unwrap(),
    );
    let call = EnforceCall {
        server: &server,
        id_token: None,
        grant_type: "authorization_code",
        litellm_user_id: Some("amy"),
        refresh_ownership: None,
        expected_nonce: Some("expected"),
    };
    let denied = auth
        .binding
        .enforce_oauth_identity_binding(&call)
        .await
        .unwrap_err();
    assert_eq!(denied.server_id, "docs");
    assert_eq!(
        auth.bridge
            .prepare_refresh(&server, None)
            .await
            .unwrap_err()
            .status,
        500
    );
}

#[tokio::test]
async fn credential_and_cache_keep_the_identity_proof() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    let state = state_over(
        &config,
        Some(RoutedStores::writer_only(Arc::new(db.store()))),
    );
    let mcp = McpState::shared(&state);
    let auth = &mcp.oauth.flows.0.auth;
    assert!(!auth.users.user_can_reach("missing", "docs").await.unwrap());
    let server = serde_json::from_str(DOCS).unwrap();
    let token = StoredToken {
        access_token: &SecretString::from("access"),
        refresh_token: Some(&SecretString::from("refresh")),
        expires_in: Some(3600),
        scopes: Some(vec!["read".to_owned()]),
    };
    let write = TokenWrite {
        user_id: "amy",
        server: &server,
        token: &token,
        identity_binding_proof: Some("proof"),
    };
    auth.tokens.store(&write).await.unwrap();
    auth.tokens.warm_cache(&write).await.unwrap();
    let saved = mcp
        .tokens
        .binding
        .as_ref()
        .oauth_credential("amy", "docs")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.identity_binding_proof.as_deref(), Some("proof"));
    let cached = mcp
        .tokens
        .caches
        .legacy
        .get_token("amy", "docs")
        .await
        .unwrap();
    assert_eq!(cached.access_token, "access");
    assert_eq!(cached.identity_binding_proof.as_deref(), Some("proof"));
    drop(mcp);
    drop(state);
    db.close().await;
}
