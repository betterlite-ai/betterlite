#![cfg(test)]

use axum::Router;
use axum::routing::get;
use betterlite_mcp::oauth_identity_binding::JsonGet as _;
use http::StatusCode;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::Documents;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn discovery() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/ok", get(async || r#"{"keys":[]}"#))
        .route("/bad", get(async || "not json"))
        .route("/missing", get(async || (StatusCode::NOT_FOUND, "{}")));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let docs = Documents(state_for(&empty_config()).shared.http.clone());
    let base = format!("http://{address}");
    let response = docs.get_json(&format!("{base}/ok")).await.unwrap();
    assert_eq!(serde_json::to_string(&response).unwrap(), r#"{"keys":[]}"#);
    let status = docs.get_json(&format!("{base}/missing")).await.unwrap_err();
    assert!(status.message.contains("404"));
    let invalid = docs.get_json(&format!("{base}/bad")).await.unwrap_err();
    assert!(invalid.message.contains("line 1"));
    tasks.shutdown().await;
}

use crate::app::mcp::state::McpState;
use crate::routes::tests::state_over;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::oauth_identity_binding::UserCredentialStore as _;
use std::sync::Arc;

#[tokio::test]
async fn credential_read() {
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let state = state_over(&empty_config(), Some(stores));
    let mcp = McpState::shared(&state);
    let credential = mcp.identity.credentials.oauth_credential("u", "s").await;
    assert!(credential.is_err());
}
