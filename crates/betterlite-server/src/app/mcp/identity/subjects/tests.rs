#![cfg(test)]

use axum::Router;
use axum::routing::get;
use betterlite_mcp::oauth_identity_binding::JsonGet as _;
use http::StatusCode;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::Documents;
use crate::routes::tests::{empty_config, state_for};
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;
use std::time::Duration;

#[rstest]
#[case::default("{}", "", Duration::from_secs(600))]
#[case::environment("{}", "1.25", Duration::from_millis(1250))]
#[case::configured("litellm_settings: {request_timeout: 7}", "19", Duration::from_secs(7))]
#[case::zero("litellm_settings: {request_timeout: 0}", "19", Duration::ZERO)]
fn document_deadline(#[case] yaml: &str, #[case] env: &str, #[case] expected: Duration) {
    let lookup = BTreeMap::from([("REQUEST_TIMEOUT".to_owned(), env.to_owned())]);
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    assert_eq!(super::deadline(&config), expected);
}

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
    let config = empty_config();
    let state = state_for(&config);
    let docs = Documents {
        client: state.shared.http.clone(),
        deadline: super::deadline(&config),
    };
    assert_eq!(docs.client.limits.connect_timeout, Duration::from_secs(10));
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
use tokio::time::timeout;

#[tokio::test(start_paused = true)]
async fn jwks_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let lookup = BTreeMap::from([("REQUEST_TIMEOUT".to_owned(), "0.25".to_owned())]);
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let binding = serde_json::from_str(&format!(
        r#"{{"issuer":"http://{address}","audiences":["mcp"]}}"#
    ))
    .unwrap();
    let keys = mcp.identity.jwks.issuer_keys(&binding);
    let error = timeout(Duration::from_secs(2), keys)
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("timeout"));
}

#[tokio::test]
async fn credential_read() {
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let state = state_over(&empty_config(), Some(stores));
    let mcp = McpState::shared(&state);
    let credential = mcp.identity.credentials.oauth_credential("u", "s").await;
    assert!(credential.is_err());
}
