#![cfg(test)]

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use betterlite_mcp::oauth_identity_binding::{JsonGet as _, UserCredentialStore as _};
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::StoredCredentials;
use crate::app::mcp::oauth_flows::upstream::tests::oauth_client;
use crate::shared_ports::tests::support::refused_port;

const DOCUMENT: &str = r#"{"keys": []}"#;

async fn issuer(tasks: &mut JoinSet<()>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/jwks", get(|| async { (StatusCode::OK, DOCUMENT) }))
        .route(
            "/missing",
            get(|| async { (StatusCode::NOT_FOUND, DOCUMENT) }),
        )
        .route("/text", get(|| async { (StatusCode::OK, "<html>") }));
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

#[tokio::test]
async fn get_json_reads_a_json_document() {
    let mut tasks = JoinSet::new();
    let base = issuer(&mut tasks).await;
    let document = oauth_client()
        .get_json(&format!("{base}/jwks"))
        .await
        .unwrap();
    assert_eq!(serde_json::to_string(&document).unwrap(), r#"{"keys":[]}"#);
}

#[rstest]
#[case::status("/missing", "Client error '404 Not Found' for url '")]
#[case::not_json("/text", "expected value")]
#[tokio::test]
async fn get_json_fails_with_the_cause_as_its_text(#[case] path: &str, #[case] cause: &str) {
    let mut tasks = JoinSet::new();
    let base = issuer(&mut tasks).await;
    let error = oauth_client()
        .get_json(&format!("{base}{path}"))
        .await
        .unwrap_err();
    assert!(error.message.starts_with(cause), "{}", error.message);
}

#[tokio::test]
async fn get_json_fails_on_a_refused_connection() {
    let refused = refused_port();
    let url = format!("http://{}/jwks", refused.address);
    oauth_client().get_json(&url).await.unwrap_err();
}

#[tokio::test]
async fn stored_credentials_without_a_database_have_no_credential() {
    let credentials = StoredCredentials { table: None };
    let found = credentials.oauth_credential("user-1", "srv-1").await;
    assert!(found.unwrap().is_none());
}
