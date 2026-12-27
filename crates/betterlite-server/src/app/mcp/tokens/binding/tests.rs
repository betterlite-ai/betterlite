#![cfg(test)]

use axum::{Router, routing::get};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::oauth_token_resolution::ports::TokenResponse;
use betterlite_db::oauth_token_resolution::{EnforceRequest, OauthBindingPort as _};
use betterlite_mcp::oauth_identity_binding::{ActiveUserEmail as _, UserCredentialStore as _};
use betterlite_mcp::server_record::binding::BindingMode;
use betterlite_mcp::server_record::{MCPOAuthIdentityBinding, MCPServer};
use betterlite_server_mcp::mcp::outbound_credentials::authz_code_refresher::ports::{
    CredentialPersist as _, PersistRequest,
};
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

async fn key_service() -> (JoinSet<()>, String, String) {
    let mut tasks = JoinSet::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{issuer}/keys");
    let discovery = format!(r#"{{"jwks_uri":"{url}"}}"#);
    let service = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(async move || discovery),
        )
        .route("/keys", get(async || r#"{"keys":[]}"#));
    tasks.spawn(async move {
        axum::serve(listener, service).await.unwrap();
    });
    (tasks, issuer, url)
}

#[rstest]
#[case::configured(true)]
#[case::discovered(false)]
#[tokio::test]
async fn validation_reuses_the_identity_key_cache(#[case] direct: bool) {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let mut server: MCPServer =
        serde_json::from_str(r#"{"server_id":"docs","name":"Docs","transport":"http"}"#).unwrap();
    let mut binding: MCPOAuthIdentityBinding = serde_json::from_str(
        r#"{"issuer":"https://issuer.example","audiences":["docs"],"mode":"enforce"}"#,
    )
    .unwrap();
    let (mut tasks, issuer, url) = key_service().await;
    binding.issuer = issuer;
    binding.jwks_url = direct.then(|| url.clone());
    server.fields.oauth_identity_binding = Some(binding.clone());
    let response = TokenResponse::from([(
        "id_token".to_owned(),
        JsonValue::String("invalid".to_owned()),
    )]);
    let request = EnforceRequest {
        server: &server,
        user_id: Some("user"),
        grant_type: "refresh_token",
        ownership: None,
        token_response: &response,
    };
    let error = mcp.tokens.binding.enforce(&request).await.unwrap_err();
    assert_eq!(error.server_id, "docs");
    tasks.shutdown().await;
    binding.jwks_url = Some(url);
    assert!(
        mcp.identity
            .jwks
            .issuer_keys(&binding)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn enforcement_requires_the_saved_credential() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let port = mcp.tokens.binding.as_ref();
    assert!(port.active_user_email("unknown").await.is_none());
    assert!(
        port.oauth_credential("user", "docs")
            .await
            .unwrap()
            .is_none()
    );
    let mut server: MCPServer =
        serde_json::from_str(r#"{"server_id":"docs","name":"Docs","transport":"http"}"#).unwrap();
    let response = TokenResponse::new();
    let check = async |target: &MCPServer| {
        let request = EnforceRequest {
            server: target,
            user_id: Some("user"),
            grant_type: "refresh_token",
            ownership: None,
            token_response: &response,
        };
        port.enforce(&request).await
    };
    assert_eq!(check(&server).await.unwrap(), None);
    server.fields.oauth_identity_binding = Some(
        serde_json::from_str(r#"{"issuer":"https://idp","audiences":["client"],"mode":"enforce"}"#)
            .unwrap(),
    );
    assert_eq!(check(&server).await.unwrap_err().server_id, "docs");
    server.fields.oauth_identity_binding.as_mut().unwrap().mode = BindingMode::Audit;
    assert_eq!(check(&server).await.unwrap(), None);
}

#[tokio::test]
async fn postgres_binding_reads_the_active_email_and_saved_proof() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_email,teams) VALUES ('amy','amy@example.com',ARRAY['docs'])"#).await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("test-key"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let credential = PersistRequest {
        user_id: "amy",
        server_id: "docs",
        access_token: "bearer",
        refresh_token: Some("refresh"),
        expires_in: None,
        scopes: None,
        identity_binding_proof: Some("proof"),
    };
    mcp.tokens.credentials.persist(&credential).await.unwrap();
    let binding = mcp.tokens.binding.as_ref();
    let email = binding.active_user_email("amy").await;
    assert_eq!(email.as_deref(), Some("amy@example.com"));
    let row = binding
        .oauth_credential("amy", "docs")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.identity_binding_proof.as_deref(), Some("proof"));
    drop(mcp);
    drop(state);
    db.close().await;
}
