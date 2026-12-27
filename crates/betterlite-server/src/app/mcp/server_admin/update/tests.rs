#![cfg(test)]

use std::error::Error as _;
use std::fs;
use std::path::PathBuf;

use axum::Router;
use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::MAX_STORED_DEPTH;
use rstest::rstest;

use super::validate_update_fields;
use crate::app::mcp::server_admin::tests::{SERVER, config, send};
use crate::routes::tests::{router, state_for};

#[rstest]
#[case::empty("")]
#[case::null(" null\n")]
#[tokio::test]
async fn empty_put_preserves_the_required_body_issue(#[case] body: &'static str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        r#"{"detail":[{"type":"missing","loc":["body"],"msg":"Field required"}]}"#
    );
}

#[tokio::test]
async fn invalid_credentials_name_the_field_without_echoing_the_value() {
    let body = r#"{"server_id":"docs","credentials":"sk-sensitive-placeholder"}"#;
    let error = validate_update_fields(body.as_bytes()).unwrap_err();
    assert!(error.source().unwrap().is::<serde_json::Error>());
    assert_eq!(format!("{error:?}"), "Invalid MCP server update field");
    assert!(!error.to_string().contains("sk-sensitive-placeholder"));
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(r#""loc":["body","credentials"]"#));
    assert!(message.contains(r#""msg":"Invalid MCP server update field: credentials""#));
    assert!(!message.contains("sk-sensitive-placeholder"));
}

#[rstest]
#[case::ignored(
    r#"{"server_id":"docs","credentials":{"api.key":"private"}}"#,
    r#""credentials","api.key""#
)]
#[case::invalid(
    r#"{"server_id":"docs","env_vars":[{"name":"a"},{"name":"b","scope":"private"}]}"#,
    r#""env_vars",1,"scope""#
)]
#[case::duplicate(
    r#"{"server_id":"docs","mcp_info":{"a":[{"x":0,"\u0078":1}]}}"#,
    r#""mcp_info","a",0,"x""#
)]
#[tokio::test]
async fn nested_errors_keep_indices_and_literal_field_names(
    #[case] body: &'static str,
    #[case] path: &str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(&format!(r#""loc":["body",{path}]"#)));
    assert!(!message.contains("private"));
}

#[test]
fn nested_maps_obey_the_mcp_depth_limit() {
    let depth = MAX_STORED_DEPTH - 2;
    let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
    let at_limit = format!(r#"{{"server_id":"docs","mcp_info":{{"x":{nested}}}}}"#);
    validate_update_fields(at_limit.as_bytes()).unwrap();
    let over_limit = format!(r#"{{"server_id":"docs","mcp_info":{{"x":[{nested}]}}}}"#);
    let error = validate_update_fields(over_limit.as_bytes()).unwrap_err();
    assert!(error.to_string().contains("depth"));
}

#[rstest]
fn replays_the_mcp_update_fields_corpus(#[files("fuzz/corpus/mcp_update_fields/*")] seed: PathBuf) {
    let bytes = fs::read(&seed).unwrap();
    let result = validate_update_fields(&bytes);
    let name = seed.file_name().unwrap().to_str().unwrap();
    if name.starts_with("valid-") {
        result.unwrap();
    } else {
        result.unwrap_err();
    }
}
